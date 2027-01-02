//! Apple Silicon bare-metal -> resident `makepad-relax` handoff & kernel service runtime.
//!
//! Receives a RAM store image (raw `MKPSTORE` or `MKPLZ401`-compressed) over USB-C (`MAKEPAD1`),
//! mounts it via `boot_store::mount_ram_store`, brings up the HDMI swapchain and cold M4 GPU
//! carveouts, writes `/sys/apple-handoff` (`MKPAPL01`), switches `TTBR0` / `VBAR_EL1` / scheduler
//! to full MakepadOS resident mode, and launches the stored resident.

use super::apple_boot_policy::Resident;
use makepad_os_core::resident_pal::resident_pal;
use super::apple_bringup::Bringup;
use super::apple_display::{DisplayBringup, HdmiBufferLimits, HdmiModeResult, HdmiSwapchainBuffer, BOOT_SWAPCHAIN_BUFFERS};
use super::apple_gpu::{map_ram, Carveouts, SURFACE1_VA, SURFACE_VA};
use super::apple_hw::{self, Regs, SmcTelemetry};
use super::apple_net_ota;
use super::apple_m0_contract::{smc_sample_due, SmcSamples};
use super::apple_pcie_hw::Ethernet;
use super::apple_trace::{self, Event};
use super::apple_usb_console::{KexecRx, UsbConsole};
use super::apple_wdt;
use super::super::{
    apple_aic, apple_mmu, jit_image_load, mm_heap, mmu::phys_to_virt, pal_arm64,
    boot_store, psci, sched_arm64, timer, uart8250, update, vectors, Arm64, RacyCell,
};
use super::super::apple_aic::media::{self, Engine};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use apple_agx::regs::{
    self, GfxIrqRecord, SgxRegs, GFX_ASC_IRQ_RECV_NOT_EMPTY, GFX_ASC_MMIO_BASE, GFX_ASC_MMIO_SIZE,
    GFX_HANDOFF_PA, GFX_IRQ_RECORD_KEY, GFX_SHARED_REGION_PA, GPTBAT_PA, GPTBAT_PA_LIMIT, GPTBAT_SIZE,
    PMP_REPORT_PA, PS_GFX_PA, SGX_MMIO_BASE, SGX_MMIO_SIZE,
};
use apple_agx::uat::UAT_PAGE_SIZE;
use apple_agx::AgxMmio;
use apple_hid_display::iomfb::ScanoutExchange;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use makepad_os_core::abi::{FramebufferInfo, PixelFormat, VirtioInputEvent, BOOT_FLAG_AB_CONFIG, BOOT_FLAG_TRIAL_BOOT};
use makepad_os_core::aead::wipe_bytes;
use makepad_os_core::csprng::FastKeyErasureRng;
use makepad_os_apple_core::apple_adt::chosen_random_seed_healthy;
use makepad_os_apple_core::apple_handoff::{
    AppleAppliedMode, AppleHandoff, AppleHandoffFb, APPLE_DISPLAY_MODES_KEY, APPLE_FB_FORMAT_BGRA8, APPLE_GPU_LOST_SLOT,
    APPLE_HANDOFF_KEY, APPLE_SET_MODE_ERR_BUSY, APPLE_SET_MODE_ERR_UNAVAILABLE, APPLE_SET_MODE_PENDING,
};
use makepad_os_apple_core::apple_silicon::PAGE_SIZE_16K;
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::{Arch, CoreRole};
use makepad_os_core::ota_phrase::{canonicalize_ota_key_text, read_stored_ota_key, OtaKeyText, StoredOtaKey, OTA_KEY_FILE_MAX, OTA_KEY_PATHS};
use makepad_os_core::{abi::ota::{lz4_frame, APPLE_STORE_UNPACKED_MAX}, lz4_boot};
use makepad_os_core::ota::{OtaStatus, Sha256};
use makepad_os_core::hal::HalError;
use makepad_os_core::self_update::{
    check_stage_image, stage_reseal, BootDecision, KernelImageKind, SelfUpdateRecord, SlotKernel, SlotResident, ResidentReject, StageReject, UpdateHandoff, UpdatePhase, TRIAL_TIMEOUT_KEY,
};
use makepad_os_core::store::{KvSnapshot, Store, STORE_BLOCK_SIZE};
use makepad_os_core::store_update::{
    AB_ACTIVE_KEY, AB_PENDING_KEY, AB_TRIES_KEY, AB_SEEN_KEY, parse_slot_byte, other_slot,
    slot_image_key, begin_trial, TrialDecision, finish_trial, finish_trial_with, TrialOutcome,
};
use makepad_os_core::lockdep::rank;
use makepad_os_core::sync::{IrqSpinLock, ServiceWake};

const HDMI_WAIT_NS: u64 = 6_000_000_000;
/// Past this many records, motion coalesces. Keys and buttons are never discarded.
const INPUT_COALESCE_AT: usize = 512;
/// 64 MiB stride (`SURFACE_VA..SURFACE3_VA`) so 4K BGRA8 (`31.64 MiB`) scanout buffers never collide.
const SURFACE2_VA: u64 = 0x20_0800_0000;
const SURFACE3_VA: u64 = 0x20_0c00_0000;
const BOOT_SURFACE_VAS: [u64; BOOT_SWAPCHAIN_BUFFERS as usize] = [SURFACE_VA, SURFACE1_VA, SURFACE2_VA, SURFACE3_VA];
/// Scanout buffers a mode change adds take GPU addresses from here, one stride each: the
/// range between the renderer's context window and its data heap.
const LATER_SURFACE_VA: u64 = 0x11_0000_0000;
const SURFACE_VA_STRIDE: u64 = SURFACE1_VA - SURFACE_VA;
const LATER_SURFACES: u32 = ((SURFACE_VA - LATER_SURFACE_VA) / SURFACE_VA_STRIDE) as u32;
const BOOT_TIME_KEY: &[u8] = b"/etc/boot-time";

#[path = "apple_house_policy.rs"]
pub(in crate::arch::arm64) mod house_policy;
use house_policy::{house_deadline, judge_boot, BootVerdict, Deadline, HouseWork, IrqTrust, Verdict, Teardown, TeardownLatch, STABLE_BOOT_NS};

macro_rules! jlog {
    ($($arg:tt)*) => {{ let _ = writeln!(apple_hw::LogWriter, $($arg)*); }};
}

/// What `apple-svc` owns: every device whose work is latency-bound (display, input, PCIe).
/// `smc` only passes through on its way to `apple-house` and back for the teardown.
/// Boxed, so that its 64 KiB kernel stack never holds it.
struct SvcBundle {
    bringup: Bringup,
    display: DisplayBringup,
    smc: Option<SmcTelemetry>,
}
// SAFETY: boot transfers the entire bundle once to the pinned core-0 service.
// All display Rc/RefCell graphs remain private to that thread.
unsafe impl Send for SvcBundle {}

static HDMI: ScanoutExchange<4> = ScanoutExchange::empty();
// Terminal acquisition bypasses scheduler/lockdep bookkeeping and cannot wake waiters.
// Keep the payload behind the same lease for both normal and fatal access.
static USB_LEASE: sched_arm64::KMutex<(), { rank::KMUTEX_USB }> = sched_arm64::KMutex::new(());
static USB_CONSOLE: RacyCell<Option<UsbConsole>> = RacyCell::new(None);

fn with_console<T>(f: impl FnOnce(&mut Option<UsbConsole>) -> T) -> T {
    let _guard = USB_LEASE.lock();
    // SAFETY: this guard excludes both other service calls and terminal acquisition.
    f(unsafe { &mut *USB_CONSOLE.get() })
}
/// The queue the HAL's injected input also runs on; its tests are in the `hal_agx` crate.
#[path = "../../../../../../relax_host/src/hal_agx/input_queue.rs"]
mod input_queue;

#[derive(Clone, Copy)]
struct HidRecord(VirtioInputEvent);

impl input_queue::InputRecord for HidRecord {
    fn parts(&self) -> (u16, u16, i32) {
        (self.0.event_type, self.0.code, self.0.value)
    }
    fn with_value(self, value: i32) -> Self {
        Self(VirtioInputEvent { value, ..self.0 })
    }
}

static INPUT_QUEUE: IrqSpinLock<input_queue::InputQueue<HidRecord>, Arm64> =
    IrqSpinLock::new(input_queue::InputQueue::new(INPUT_COALESCE_AT));
const EMPTY_FB: FramebufferInfo = FramebufferInfo {
    present: 0,
    format: 0,
    phys_base: 0,
    size: 0,
    width: 0,
    height: 0,
    stride_pixels: 0,
    bpp: 0,
};

static BOOT_FB: IrqSpinLock<(FramebufferInfo, u64), Arm64> =
    IrqSpinLock::new((EMPTY_FB, 0));
static SVC_BUNDLE: RacyCell<Option<Box<SvcBundle>>> = RacyCell::new(None);
static REBOOT_REQUESTED: AtomicBool = AtomicBool::new(false);
static HEADLESS_SWAPCHAIN: AtomicBool = AtomicBool::new(false);
static HEADLESS_SLOT: AtomicU32 = AtomicU32::new(0);
static HEADLESS_FB_COUNT: AtomicU32 = AtomicU32::new(0);
static SVC_SLEEP_WORD: AtomicU32 = AtomicU32::new(0);
/// The soonest pass a source of `apple-svc` asked for in its current pass (monotonic ns).
static SVC_DEADLINE: AtomicU64 = AtomicU64::new(u64::MAX);
/// `apple-svc` is overwriting the store and arms the watchdog itself.
static SVC_EXCLUSIVE: AtomicBool = AtomicBool::new(false);
static HOUSE_WAKE: ServiceWake = ServiceWake::new();
static TEARDOWN: TeardownLatch = TeardownLatch::new();
/// The telemetry session on its way between the two threads: `apple-svc` puts it here before
/// it spawns `apple-house`, which returns it before the latch reaches `Drained`.
static SMC_PASS: RacyCell<Option<SmcTelemetry>> = RacyCell::new(None);
/// A full store image from the USB console, for the owner of the SSD.
static FLASH_BLOB: IrqSpinLock<Option<KexecRx>, Arm64> = IrqSpinLock::new(None);
static INPUT_SEQ: AtomicU32 = AtomicU32::new(0);
static JIT_LAUNCH_DONE: AtomicBool = AtomicBool::new(false);
// Keep the presentation with its slot so a racing frame cannot re-arm a completed trial.
static AB_PENDING_SLOT: AtomicU8 = AtomicU8::new(0);
/// This boot's attempt at the pending trial is on disk.
static TRIAL_RECORDED: AtomicBool = AtomicBool::new(false);
const AB_PRESENTED: u8 = 1 << 7;
/// [`AppleHandoff::crc`] of this boot, which the mode catalog names.
static HANDOFF_CRC: AtomicU32 = AtomicU32::new(0);

const MODE_IDLE: u32 = 0;
const MODE_CLAIMED: u32 = 1;
const MODE_ASKED: u32 = 2;
const MODE_RUNNING: u32 = 3;
const MODE_SETTLED: u32 = 4;
/// One mode request at a time crosses from the renderer to the display service: the renderer
/// claims the slot and names the mode, the service runs it and settles it with the outcome,
/// the renderer reads that once.
static MODE_PHASE: AtomicU32 = AtomicU32::new(MODE_IDLE);
/// `timing_id << 32 | color_id` of the request in the slot.
static MODE_IDS: AtomicU64 = AtomicU64::new(0);
static MODE_OUTCOME: IrqSpinLock<Option<(i32, AppleAppliedMode)>, Arm64> = IrqSpinLock::new(None);

pub(in crate::arch::arm64) fn boot_fb_info() -> (FramebufferInfo, u64) {
    *BOOT_FB.lock()
}

pub(in crate::arch::arm64) fn poll_input_events(out: &mut [VirtioInputEvent], timeout_ns: i64) -> i64 {
    let deadline = (timeout_ns > 0).then(|| timer::monotonic_ns().saturating_add(timeout_ns as u64));
    loop {
        // The futex compares again under the scheduler lock. Publication
        // between draining the queue and going to sleep cannot lose a wake.
        let seq = INPUT_SEQ.load(Ordering::Acquire);
        let n = drain_input(out);
        if n != 0 || timeout_ns == 0 || out.is_empty() { return n as i64; }
        let left = deadline.map_or(-1, |end| end.saturating_sub(timer::monotonic_ns()) as i64);
        if left == 0 { return 0; }
        match sched_arm64::futex_wait(INPUT_SEQ.as_ptr(), seq, left) {
            0 | -11 => continue, // woken or EAGAIN
            -110 => return 0, // ETIMEDOUT
            err => return i64::from(err),
        }
    }
}

fn drain_input(out: &mut [VirtioInputEvent]) -> usize {
    let mut q = INPUT_QUEUE.lock();
    apple_trace::sample(Event::Poll, 1);
    let mut n = 0;
    while n < out.len() {
        let Some(ev) = q.pop_front() else { break };
        out[n] = ev.0;
        n += 1;
    }
    drop(q);
    if n > 0 { apple_trace::sample(Event::Consumed, n); }
    n
}

pub(in crate::arch::arm64) fn request_reboot() {
    REBOOT_REQUESTED.store(true, Ordering::Release);
    wake_house();
}

pub(in crate::arch::arm64) fn wake_house() {
    HOUSE_WAKE.notify(|word| { sched_arm64::futex_wake(word, 1); });
}

/// A source of `apple-svc` needs a pass at `ns` even if nothing wakes the thread before. It says
/// so again in every pass.
pub(super) fn note_deadline(ns: u64) {
    SVC_DEADLINE.fetch_min(ns, Ordering::Relaxed);
}

/// Bit per CPU cluster that `apple-svc` saw idle in its last pass.
static IDLE_CLUSTERS: AtomicU8 = AtomicU8::new(0);

fn busy_clusters() -> Option<u8> {
    super::super::apple_cpu_dvfs::snapshots().map(|s| s.iter().enumerate().fold(0, |m, (i, c)| m | u8::from(c.busy_mask != 0) << i))
}

/// Applies the clocks the scheduler asked for, and returns how long they may stay as they are
/// unless [`note_clock_demand`], or a busy cluster that goes idle, wakes the thread.
fn service_clocks() -> u64 {
    super::super::apple_cpu_dvfs::service();
    let Some(busy) = busy_clusters() else { return u64::MAX };
    IDLE_CLUSTERS.store(!busy & 3, Ordering::SeqCst);
    note_clock_demand();
    super::super::apple_cpu_dvfs::service_sleep_ns(u64::MAX)
}

/// The scheduler only publishes a cluster's wish for its full clock: `apple-svc` applies it.
/// Called where a sleeping core gets work: at the end of an interrupt, and by the threads of
/// core 0. Costs a fence and a load unless a cluster was idle.
#[cfg_attr(relax, makepad::irq_context)]
pub(in crate::arch::arm64) fn note_clock_demand() {
    // Pairs with the store above: either this sees the idle bit, or that pass sees the work.
    core::sync::atomic::fence(Ordering::SeqCst);
    let idle = IDLE_CLUSTERS.load(Ordering::SeqCst);
    if idle == 0 || sched_arm64::thread_is_rt() != 0 { return; }
    let due = idle & busy_clusters().unwrap_or(0);
    if due != 0 && IDLE_CLUSTERS.fetch_and(!due, Ordering::SeqCst) & due != 0 { wake_svc(); }
}

/// Shared futex word that `apple_svc_entry` sleeps on between ticks.
pub(in crate::arch::arm64) fn svc_sleep_word() -> &'static AtomicU32 {
    &SVC_SLEEP_WORD
}

/// Wakes the core-0 `apple-svc` thread immediately.
pub(in crate::arch::arm64) fn wake_svc() {
    SVC_SLEEP_WORD.fetch_add(1, Ordering::Release);
    sched_arm64::futex_wake(SVC_SLEEP_WORD.as_ptr(), 1);
}

// Exclusive handoff only at startup, DART failure and shutdown. Packet processing
// never takes this lock and never borrows the service thread's PCIe controller.
static ETH_BUNDLE: IrqSpinLock<Option<Box<Ethernet>>, Arm64> = IrqSpinLock::new(None);
const ETH_STOPPED: u32 = 0;
const ETH_RUNNING: u32 = 1;
const ETH_STOPPING: u32 = 2;
static ETH_STATE: AtomicU32 = AtomicU32::new(ETH_STOPPED);

pub(in crate::arch::arm64) fn wake_eth() {
    if ETH_STATE.load(Ordering::Acquire) == ETH_STOPPED {
        wake_svc();
        return;
    }
    super::super::raw_net::wake_service();
}

pub(super) fn start_eth(slot: &mut Option<Box<Ethernet>>) {
    if !TEARDOWN.is_open() { return; }
    let Some(net) = slot.take() else { return };
    *ETH_BUNDLE.lock() = Some(net);
    ETH_STATE.store(ETH_RUNNING, Ordering::Release);
    // Unpinned: every wake takes the least busy E core (core 0, the service thread's, last),
    // so a busy core never holds the packet path back.
    if sched_arm64::spawn_kernel_thread(apple_eth_entry, core::ptr::null_mut(), None).is_none() {
        ETH_STATE.store(ETH_STOPPED, Ordering::Release);
        *slot = ETH_BUNDLE.lock().take();
        jlog!("[eth] cannot spawn apple-eth, continuing on apple-svc");
    }
}

pub(super) fn returned_eth() -> Option<Box<Ethernet>> {
    if ETH_STATE.load(Ordering::Acquire) != ETH_STOPPED { return None; }
    ETH_BUNDLE.lock().take()
}

extern "C" fn apple_eth_entry(_arg: *mut u8) {
    let name = b"apple-eth";
    sched_arm64::thread_set_name(name.as_ptr(), name.len());
    // Packets wait for the UI, and the E cores carry them.
    sched_arm64::thread_set_sched(makepad_os_core::abi::SCHED_CLASS_INTERACTIVE, makepad_os_core::abi::CORE_PREF_LITTLE_ONLY);
    let mut net = ETH_BUNDLE.lock().take().expect("Ethernet worker owns the NICs");
    let mut last_sec = timer::monotonic_ns() / 1_000_000_000;
    loop {
        if ETH_STATE.load(Ordering::Acquire) != ETH_RUNNING { break; }
        let now = timer::monotonic_ns();
        let sec = now / 1_000_000_000;
        let wait_ns = net.poll(now, sec != last_sec, &mut apple_hw::LogWriter);
        last_sec = sec;
        if net.needs_service() { break; }
        net.rest(wait_ns);
    }
    // Nobody but this thread sleeps on the word the interrupts advance.
    net.close_irqs();
    *ETH_BUNDLE.lock() = Some(net);
    ETH_STATE.store(ETH_STOPPED, Ordering::Release);
    sched_arm64::futex_wake(ETH_STATE.as_ptr(), 1);
    wake_svc();
}

/// Asks `apple-eth` to hand the NICs back. It wakes `apple-svc` once they are here.
pub(super) fn recall_eth() {
    if ETH_STATE.compare_exchange(ETH_RUNNING, ETH_STOPPING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        wake_eth();
    }
}

/// The worker's longest pass is one batch and one PHY transaction.
const ETH_STOP_NS: u64 = 1_000_000_000;

/// Recalls the NICs and waits for them. A worker that keeps them leaves no safe DMA teardown.
fn stop_eth() {
    recall_eth();
    let end = timer::monotonic_ns().saturating_add(ETH_STOP_NS);
    while ETH_STATE.load(Ordering::Acquire) == ETH_STOPPING {
        let left = end.saturating_sub(timer::monotonic_ns());
        if left == 0 {
            jlog!("[eth] worker still active, resetting without DMA teardown");
            apple_wdt::reboot_now(1);
        }
        sched_arm64::futex_wait(ETH_STATE.as_ptr(), ETH_STOPPING, left as i64);
    }
}

pub(super) fn flush_fatal_log(cursor: Option<usize>) {
    if !USB_LEASE.try_acquire_fatal() { return; }
    // SAFETY: terminal acquisition is exclusive and is never released before hardware reset.
    if let Some(usb) = unsafe { &mut *USB_CONSOLE.get() } {
        usb.flush_fatal_log(cursor);
    }
}

extern "C" fn mmio_r32_cb(base_va: u64, len: u32, off: u32) -> u32 {
    AgxMmio::r32(&Regs::from_va(base_va, len), off)
}

extern "C" fn mmio_w32_cb(base_va: u64, len: u32, off: u32, val: u32) {
    AgxMmio::w32(&Regs::from_va(base_va, len), off, val);
}

extern "C" fn mmio_r64_cb(base_va: u64, len: u32, off: u32) -> u64 {
    AgxMmio::r64(&Regs::from_va(base_va, len), off)
}

extern "C" fn mmio_w64_cb(base_va: u64, len: u32, off: u32, val: u64) {
    AgxMmio::w64(&Regs::from_va(base_va, len), off, val);
}

extern "C" fn hdmi_acquire_cb() -> i32 {
    apple_wdt::frame_acquired(if HEADLESS_SWAPCHAIN.load(Ordering::Acquire) {
        let count = HEADLESS_FB_COUNT.load(Ordering::Acquire).max(2);
        Some((HEADLESS_SLOT.fetch_add(1, Ordering::Relaxed) % count) as usize)
    } else {
        HDMI.acquire().or_else(|| {
            // Say so before the second look: a buffer offered after it wakes the renderer.
            SCANOUT_WANTED.store(true, Ordering::SeqCst);
            HDMI.acquire()
        })
    })
}

/// The renderer found no free scanout buffer.
static SCANOUT_WANTED: AtomicBool = AtomicBool::new(false);

/// A buffer the display let go is free again. A renderer that waits for one sleeps on the GPU
/// mailbox's word.
pub(super) fn scanout_offered() {
    core::sync::atomic::fence(Ordering::SeqCst);
    if SCANOUT_WANTED.load(Ordering::SeqCst) && SCANOUT_WANTED.swap(false, Ordering::SeqCst) { media::notify(Engine::Gfx); }
}

fn note_trial_frame() -> bool {
    let slot = AB_PENDING_SLOT.load(Ordering::Acquire);
    matches!(slot, b'A' | b'B')
        && AB_PENDING_SLOT.compare_exchange(slot, slot | AB_PRESENTED, Ordering::AcqRel, Ordering::Relaxed).is_ok()
}

extern "C" fn hdmi_present_cb(slot: u32) -> i32 {
    if HEADLESS_SWAPCHAIN.load(Ordering::Acquire) {
        if note_trial_frame() { wake_house(); }
    } else {
        if !HDMI.queue(slot as usize) { return -1; }
        wake_svc();
    }
    apple_wdt::end_frame();
    apple_wdt::ui_progress();
    apple_trace::sample(Event::Scanout, 1);
    0
}

extern "C" fn hdmi_release_cb(slot: u32) {
    if slot == APPLE_GPU_LOST_SLOT { return apple_wdt::gpu_lost(); }
    apple_wdt::end_frame();
    if !HEADLESS_SWAPCHAIN.load(Ordering::Acquire) {
        HDMI.cancel(slot as usize);
    }
}

/// `AppleDisplayCatalog::hdmi_set_mode_delta`. It never blocks: the first call hands the mode
/// to the display service, later calls with the same ids poll it, and the settled outcome is
/// read once into `out`.
extern "C" fn hdmi_set_mode_cb(timing_id: u32, color_id: u32, out: *mut AppleAppliedMode) -> i32 {
    if HEADLESS_SWAPCHAIN.load(Ordering::Acquire) {
        return APPLE_SET_MODE_ERR_UNAVAILABLE;
    }
    let ids = u64::from(timing_id) << 32 | u64::from(color_id);
    let phase = MODE_PHASE.load(Ordering::Acquire);
    let same = MODE_IDS.load(Ordering::Acquire) == ids;
    match phase {
        MODE_SETTLED if same => {
            let Some((code, applied)) = MODE_OUTCOME.lock().take() else { return APPLE_SET_MODE_PENDING };
            if !out.is_null() {
                // SAFETY: the catalog documents `out` as storage for one `AppleAppliedMode`.
                unsafe { out.write(applied) };
            }
            MODE_PHASE.store(MODE_IDLE, Ordering::Release);
            code
        }
        // An outcome nobody read belongs to a renderer that is gone.
        MODE_IDLE | MODE_SETTLED => {
            if MODE_PHASE.compare_exchange(phase, MODE_CLAIMED, Ordering::AcqRel, Ordering::Acquire).is_err() {
                return APPLE_SET_MODE_ERR_BUSY;
            }
            MODE_OUTCOME.lock().take();
            MODE_IDS.store(ids, Ordering::Release);
            MODE_PHASE.store(MODE_ASKED, Ordering::Release);
            wake_svc();
            APPLE_SET_MODE_PENDING
        }
        MODE_ASKED | MODE_RUNNING if same => APPLE_SET_MODE_PENDING,
        _ => APPLE_SET_MODE_ERR_BUSY,
    }
}

/// The renderer's description of one swapchain buffer: its memory by id at a GPU address
/// that never changes.
fn scanout_fb(buffer: &HdmiSwapchainBuffer) -> Option<AppleHandoffFb> {
    let fb = buffer.fb;
    let gpu_va = match BOOT_SURFACE_VAS.get(buffer.id as usize) {
        Some(&va) => va,
        None => {
            let later = buffer.id - BOOT_SWAPCHAIN_BUFFERS;
            if later >= LATER_SURFACES { return None; }
            LATER_SURFACE_VA + u64::from(later) * SURFACE_VA_STRIDE
        }
    };
    let bytes = (u64::from(fb.stride) * u64::from(fb.height)).next_multiple_of(UAT_PAGE_SIZE);
    if bytes > SURFACE_VA_STRIDE { return None; }
    let va = map_ram(fb.phys_addr, bytes)?;
    Some(AppleHandoffFb {
        pa: fb.phys_addr,
        va,
        gpu_va,
        width: fb.width,
        height: fb.height,
        stride: fb.stride,
        format: APPLE_FB_FORMAT_BGRA8,
    })
}

fn boot_fb(f0: &AppleHandoffFb) -> (FramebufferInfo, u64) {
    (
        FramebufferInfo {
            present: 1,
            format: PixelFormat::Bgrx8888 as u32,
            phys_base: f0.pa,
            size: u64::from(f0.stride) * u64::from(f0.height),
            width: f0.width,
            height: f0.height,
            stride_pixels: f0.stride / 4,
            bpp: 32,
        },
        f0.va,
    )
}

/// Runs the renderer's mode request on the display owner and settles it with the display
/// that request left.
fn service_mode_request(display: &mut DisplayBringup) {
    let result = match MODE_PHASE.load(Ordering::Acquire) {
        MODE_ASKED => {
            let ids = MODE_IDS.load(Ordering::Acquire);
            let limits = HdmiBufferLimits { pa_limit: GPTBAT_PA_LIMIT, ids: BOOT_SWAPCHAIN_BUFFERS + LATER_SURFACES };
            let code = display.hdmi_request_mode((ids >> 32) as u32, ids as u32, limits);
            if code == APPLE_SET_MODE_PENDING {
                MODE_PHASE.store(MODE_RUNNING, Ordering::Release);
                return;
            }
            HdmiModeResult { code, new_swapchain: false }
        }
        MODE_RUNNING => match display.hdmi_take_mode_result() {
            Some(result) => result,
            None => return,
        },
        _ => return,
    };
    let mut applied = display.hdmi_applied_mode();
    if result.new_swapchain {
        for buffer in display.hdmi_swapchain() {
            let slot = applied.fb_count as usize;
            // Slots are the renderer's buffer indices: the list stops at the first gap.
            let Some(fb) = (buffer.slot == slot && slot < applied.fbs.len()).then(|| scanout_fb(&buffer)).flatten() else { break };
            applied.fbs[slot] = fb;
            applied.fb_count += 1;
        }
        if let Some(f0) = applied.fbs_slice().first() {
            *BOOT_FB.lock() = boot_fb(f0);
        }
    }
    jlog!(
        "[apple-jit] HDMI mode request settled: code={} {}x{}@{}mHz, {} new scanout buffers",
        result.code, applied.output_width, applied.output_height, applied.refresh_mhz, applied.fb_count
    );
    *MODE_OUTCOME.lock() = Some((result.code, applied));
    MODE_PHASE.store(MODE_SETTLED, Ordering::Release);
}

/// Writes the monitor's mode catalog next to the handoff, or removes the one an earlier boot
/// left when this boot has no monitor to describe.
fn publish_display_modes(display: &DisplayBringup) {
    let key = APPLE_DISPLAY_MODES_KEY.as_bytes();
    let delta = (hdmi_set_mode_cb as *const () as usize as u64).wrapping_sub(seam_faults_cb as *const () as usize as u64) as i64;
    let record = display.hdmi_display_modes(HANDOFF_CRC.load(Ordering::Acquire), i32::try_from(delta).unwrap_or_default());
    let written = boot_store::with_store(|s| match &record {
        Some(bytes) => s.put_kv(key, bytes),
        None if s.stat_kv(key)?.is_some() => s.delete_kv(key),
        None => Ok(()),
    });
    match (written, record) {
        (Ok(()), Some(bytes)) => jlog!("[apple-jit] wrote {APPLE_DISPLAY_MODES_KEY} ({} bytes)", bytes.len()),
        (Ok(()), None) => (),
        (Err(e), _) => jlog!("[apple-jit] failed to update {APPLE_DISPLAY_MODES_KEY}: {e:?}"),
    }
}

/// Writes this boot's media engine record under `key`, or deletes the one an earlier boot left:
/// the store outlives the kernel, and that record's entry points name the earlier kernel's code.
fn publish_media_handoff<const N: usize>(key: &str, record: &Result<[u8; N], String>, engine: &str, seam_pre: u32, serror_pre: bool) {
    let written = boot_store::with_store(|s| match record {
        Ok(bytes) => s.put_kv(key.as_bytes(), bytes),
        Err(_) if s.stat_kv(key.as_bytes())?.is_some() => s.delete_kv(key.as_bytes()),
        Err(_) => Ok(()),
    });
    match (record, written) {
        (Ok(bytes), Ok(())) => jlog!(
            "[apple-jit] wrote {key} ({} bytes; seam={seam_pre}->{} serror={serror_pre}->{})",
            bytes.len(),
            apple_hw::seam_faults(),
            apple_hw::serror_pending(),
        ),
        (Ok(_), Err(e)) => jlog!("[apple-jit] failed to write {key}: {e:?}"),
        (Err(why), Ok(())) => jlog!("[apple-jit] hardware {engine} unavailable: {why}"),
        (Err(why), Err(e)) => jlog!("[apple-jit] hardware {engine} unavailable: {why}; cannot delete {key}: {e:?}"),
    }
}

/// Routes the GFX ASC receive interrupt to its futex and writes [`GfxIrqRecord`]; without the
/// record the userspace driver keeps its timed mailbox poll.
fn publish_gpu_irq() {
    let key = GFX_IRQ_RECORD_KEY.as_bytes();
    let record = media::register_engine(Engine::Gfx, &[GFX_ASC_IRQ_RECV_NOT_EMPTY], None).then(|| GfxIrqRecord {
        handoff_crc: HANDOFF_CRC.load(Ordering::Acquire),
        arm: gfx_irq_arm_cb as *const () as usize as u64,
        wait: gfx_irq_wait_cb as *const () as usize as u64,
        vsync: hdmi_vsync_cb as *const () as usize as u64,
    });
    let written = boot_store::with_store(|s| match &record {
        Some(record) => s.put_kv(key, &record.to_bytes()),
        None if s.stat_kv(key)?.is_some() => s.delete_kv(key),
        None => Ok(()),
    });
    match (written, record) {
        (Ok(()), Some(_)) => jlog!("[apple-jit] GFX ASC receive IRQ {GFX_ASC_IRQ_RECV_NOT_EMPTY:#x} routed; wrote {GFX_IRQ_RECORD_KEY}"),
        (Ok(()), None) => jlog!("[apple-jit] GFX ASC receive IRQ unavailable; the AGX mailbox stays polled"),
        (Err(e), _) => jlog!("[apple-jit] failed to update {GFX_IRQ_RECORD_KEY}: {e:?}"),
    }
}

/// Keep DCP mailbox traffic on the display owner, off the renderer's stack. The pipe's own
/// poll runs on its mailbox interrupt (or its timer); queued frames and mode requests are
/// looked at on every pass, as their callers wake this thread.
/// A busy DCP keeps its queued frame. Only a D590 retirement frees a displayed buffer.
fn service_display(display: &mut DisplayBringup) {
    display.poll();
    if HEADLESS_SWAPCHAIN.load(Ordering::Acquire) { return; }
    service_mode_request(display);
    match display.hdmi_service_swapchain(&HDMI) {
        Ok(false) => (),
        Ok(true) => {
            apple_trace::sample(Event::Display, 1);
            note_trial_frame();
        }
        Err(e) => jlog!("[apple-jit] HDMI submit failed: {e}"),
    }
}

/// GPU pages taken from the frame allocator, zeroed and cleaned at once: 256 KiB.
const GPU_RUN_ORDER: usize = 4;
const _: () = assert!(apple_mmu::PAGE_16K_ORDER == 0, "a run's frames are the GPU's pages");
/// The part of the last run not handed out yet: its first page and how many follow in a row.
static GPU_SPARE: IrqSpinLock<(u64, usize), Arm64> = IrqSpinLock::new((0, 0));

/// `pages` fresh GPU pages in a row, zeroed and cleaned. They are freed one by one.
fn gpu_pages(pa: Option<u64>, pages: usize) -> Option<u64> {
    let pa = pa?;
    let bytes = pages * PAGE_SIZE_16K;
    if pa.checked_add(bytes as u64).is_none_or(|end| end > GPTBAT_PA_LIMIT) {
        free_gpu_pages(pa, pages);
        return None;
    }
    // SAFETY: newly allocated exclusive frames in the direct map.
    unsafe { mm_heap::zero_frames(pa, bytes) };
    apple_hw::dma_sync(phys_to_virt(pa), bytes);
    Some(pa)
}

fn free_gpu_pages(pa: u64, pages: usize) {
    for i in 0..pages as u64 { mm_heap::free_frames(pa + i * UAT_PAGE_SIZE, apple_mmu::PAGE_16K_ORDER); }
}

fn take_gpu_page() -> Option<u64> {
    {
        let mut spare = GPU_SPARE.lock();
        if spare.1 != 0 {
            let pa = spare.0;
            *spare = (pa + UAT_PAGE_SIZE, spare.1 - 1);
            return Some(pa);
        }
    }
    // Zeroing and cleaning happen outside the lock.
    const RUN: usize = 1 << GPU_RUN_ORDER;
    let Some(pa) = gpu_pages(mm_heap::alloc_run(GPU_RUN_ORDER), RUN) else {
        // RAM is too fragmented for a run, or short of it.
        return gpu_pages(mm_heap::alloc_frames(apple_mmu::PAGE_16K_ORDER), 1);
    };
    // Another thread may have put its run there meanwhile: that one goes back.
    let old = core::mem::replace(&mut *GPU_SPARE.lock(), (pa + UAT_PAGE_SIZE, RUN - 1));
    free_gpu_pages(old.0, old.1);
    Some(pa)
}

extern "C" fn gpu_alloc_16k_cb(out_pa: *mut u64, out_va: *mut u64) -> i32 {
    if out_pa.is_null() || out_va.is_null() {
        return -1;
    }
    let Some(pa) = take_gpu_page() else { return -1 };
    // SAFETY: the caller passes two writable words.
    unsafe {
        *out_pa = pa;
        *out_va = phys_to_virt(pa);
    }
    0
}

extern "C" fn gpu_free_16k_cb(pa: u64) -> i32 {
    if pa == 0 || (pa & (PAGE_SIZE_16K as u64 - 1)) != 0 {
        return -1;
    }
    mm_heap::free_frames(pa, apple_mmu::PAGE_16K_ORDER);
    0
}

extern "C" fn seam_faults_cb() -> u32 {
    apple_hw::seam_faults()
}

/// `D590`s that put one of our swaps on screen, and the kernel monotonic time of each in a ring
/// indexed by that count; written only by the display owner.
static VSYNC_SEQ: AtomicU64 = AtomicU64::new(0);
static VSYNC_NS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Publishes one displayed swap. The `D590` record's own timestamps (§8.2) have no documented
/// clock, so the latch time is when the callback reached the kernel.
pub(in crate::arch::arm64) fn record_vsync(latch_ns: u64) {
    let seq = VSYNC_SEQ.load(Ordering::Relaxed).wrapping_add(1);
    // Orders the previous count's publication before this slot's overwrite (see `hdmi_vsync`).
    core::sync::atomic::fence(Ordering::Release);
    VSYNC_NS[seq as usize % VSYNC_NS.len()].store(latch_ns, Ordering::Relaxed);
    VSYNC_SEQ.store(seq, Ordering::Release);
}

/// `(count, latch_ns)` of the newest displayed swap: `count` grows by one per `D590` that put
/// one of our swaps on screen and stays put while nothing is presented; `latch_ns` is the
/// kernel monotonic time that `D590` arrived. `(0, 0)` before the first. Lock-free: a reader
/// retries only if the display owner rewrote the slot it was reading.
fn hdmi_vsync() -> (u64, u64) {
    loop {
        let seq = VSYNC_SEQ.load(Ordering::Acquire);
        let ns = VSYNC_NS[seq as usize % VSYNC_NS.len()].load(Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::Acquire);
        // The writer reuses this slot only after publishing `seq + 3`.
        if VSYNC_SEQ.load(Ordering::Relaxed).wrapping_sub(seq) < VSYNC_NS.len() as u64 - 1 {
            return (seq, ns);
        }
    }
}

/// [`GfxIrqRecord::vsync`].
extern "C" fn hdmi_vsync_cb(out: *mut [u64; 2]) -> i32 {
    if out.is_null() { return -22; }
    let (count, latch_ns) = hdmi_vsync();
    // SAFETY: the driver passes a writable `[u64; 2]`.
    unsafe { out.write([count, latch_ns]) };
    if count == 0 { -11 } else { 0 }
}

/// [`GfxIrqRecord::arm`].
extern "C" fn gfx_irq_arm_cb(count: *mut u32) -> i32 {
    if count.is_null() { return -22; }
    // SAFETY: the driver passes a writable `u32`. The count is read before the unmask, so an
    // interrupt taken right after it always moves the count past the stored value.
    unsafe { count.write(media::sequence(Engine::Gfx)) };
    if media::arm(Engine::Gfx) { 0 } else { -19 }
}

/// [`GfxIrqRecord::wait`].
extern "C" fn gfx_irq_wait_cb(seen: u32, timeout_ns: i64) -> u32 {
    media::wait(Engine::Gfx, seen, timeout_ns)
}

/// Raw uploads borrow their staging frames. Compressed uploads own their bounded output.
fn unpack_store_image(bytes: &[u8]) -> Result<Cow<'_, [u8]>, &'static str> {
    let kick = || { apple_wdt::arm_recovery(30); };
    let image = if lz4_boot::is_mkplz4(bytes) {
        let hdr = lz4_boot::parse_header(bytes, APPLE_STORE_UNPACKED_MAX as u64)
            .map_err(|_| "invalid MKPLZ401 store header")?;
        let len = hdr.uncompressed_len as usize;
        if len < 2 * STORE_BLOCK_SIZE || len % STORE_BLOCK_SIZE != 0 { return Err("invalid MKPLZ401 store size"); }
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| "out of memory for unpacked store")?;
        out.resize(len, 0);
        let mut sha = Sha256::new();
        for e in lz4_boot::blocks(bytes, &hdr) {
            kick();
            let chunk = &mut out[e.raw_off..e.raw_off + e.raw_len];
            lz4_boot::decode_block(&e, bytes, chunk).map_err(|_| "corrupt MKPLZ401 store block")?;
            sha.update(chunk);
        }
        if sha.finalize() != hdr.payload_sha256 { return Err("MKPLZ401 store SHA-256 mismatch"); }
        Cow::Owned(out)
    } else if bytes.starts_with(&lz4_frame::MAGIC) {
        Cow::Owned(lz4_frame::decode(bytes, APPLE_STORE_UNPACKED_MAX, lz4_boot::decompress_lz4_block, kick)?)
    } else {
        Cow::Borrowed(bytes)
    };
    if image.len() < 2 * STORE_BLOCK_SIZE || image.len() % STORE_BLOCK_SIZE != 0 {
        return Err("store length is not a valid 4 KiB block multiple");
    }
    Ok(image)
}

/// The cold USB path is the sole owner of the verified mount. No JIT reader
/// or mapping may outlive the base pack that this transaction replaces.
pub(super) fn refresh_system(mut blob: KexecRx, usb: &mut UsbConsole, log: &mut dyn Write) -> bool {
    use makepad_os_core::hal::HalError;
    use makepad_os_core::store::{BlockDevice, Store, workspace_len};
    let mut update = || -> Result<u64, HalError> {
        let _ = apple_wdt::arm_recovery(30);
        if !lz4_boot::is_mkplz4(blob.bytes()) { return Err(HalError::InvalidArg); }
        let Cow::Owned(mut image) = unpack_store_image(blob.bytes()).map_err(|_| HalError::Corrupt)? else {
            return Err(HalError::InvalidArg);
        };
        let _ = apple_wdt::arm_recovery(170);
        boot_store::with_store(|target| {
            let boot_store::StoreDev::AnsNvme(cache) = target.device() else { return Err(HalError::Unsupported) };
            cache.inner().validate_image(&image)?;
            if target.stat_kv(AB_PENDING_KEY)?.is_some()
                || target.stat_kv(makepad_os_core::self_update::SELF_UPDATE_KEY)?.is_some()
            {
                return Err(HalError::AlreadyMapped);
            }
            let mut slot = [0; 16];
            let n = target.get_kv(AB_ACTIVE_KEY, &mut slot)?;
            let active = parse_slot_byte(&slot[..n]).ok_or(HalError::InvalidArg)?;
            let next = other_slot(active);
            let mut workspace = alloc::vec![0; workspace_len(image.block_count())];
            let mut release = Store::mount(image.as_mut_slice(), &mut workspace)?;
            // Validate the resident before committing its source tree. An
            // architecture mismatch here would affect both kernel slots.
            {
                let key = makepad_os_core::self_update::shared_resident_key(&mut release)?.ok_or(HalError::NotFound)?;
                let len = release.open_kv_read(key)?.len();
                let limit = makepad_os_core::ota::MAX_JIT_IMAGE_BYTES;
                if len == 0 || len as u64 > limit { return Err(HalError::InvalidArg); }
                let mut packed = KexecRx::new(len).ok_or(HalError::OutOfMemory)?;
                release.get_kv(key, packed.bytes())?;
                let hdr = lz4_boot::parse_header(packed.bytes(), limit).map_err(|_| HalError::Corrupt)?;
                let mut elf = KexecRx::new(hdr.uncompressed_len as usize).ok_or(HalError::OutOfMemory)?;
                lz4_boot::decompress_image(packed.bytes(), elf.bytes(), limit).map_err(|_| HalError::Corrupt)?;
                jit_image_load::parse_jit_elf(elf.bytes()).map_err(|_| HalError::Corrupt)?;
            }
            let n = release.get_kv(AB_ACTIVE_KEY, &mut slot)?;
            let source = slot_image_key(parse_slot_byte(&slot[..n]).ok_or(HalError::InvalidArg)?);
            let len = release.open_kv_read(source)?.len();
            if !(64..=makepad_os_core::kernel_verify::KEXEC_MAX_BYTES).contains(&len) {
                return Err(HalError::InvalidArg);
            }
            let mut kernel = KexecRx::new(len).ok_or(HalError::OutOfMemory)?;
            release.get_kv(source, kernel.bytes())?;
            makepad_os_core::kernel_verify::verify_arm64_kernel_image_for_page_size(kernel.bytes(), PAGE_SIZE_16K as u64)
                .map_err(|_| HalError::Corrupt)?;
            // Prepare the trial in RAM. The previous kernel remains available
            // until the new one has actually presented a desktop frame.
            if source != slot_image_key(next) { release.put_kv(slot_image_key(next), kernel.bytes())?; }
            release.put_kv(AB_PENDING_KEY, &[next])?;
            release.put_kv(AB_TRIES_KEY, b"3")?;
            release.put_kv(AB_SEEN_KEY, b"3")?;
            // The JIT, `/git/`, `/apps/`, `/std/`, `/vm/` and the release's packs follow the
            // release; device and user state never does.
            let trial = [slot_image_key(next), AB_PENDING_KEY, AB_TRIES_KEY, AB_SEEN_KEY];
            let _ = writeln!(log, "[usb-rescue] refreshing system and staging trial slot {}", next as char);
            // The release is good. The slot's new kernel starts with its resident.
            SlotResident::stage_unpair(target, next - b'A')?;
            if target.in_transaction() { target.commit()?; }
            makepad_os_core::store_update::refresh_system(target, &mut release, &trial)?;
            Ok(target.superblock().generation)
        })
    };
    match update() {
        Ok(generation) => {
            let _ = writeln!(log, "[usb-rescue] system generation {generation} committed");
            usb.finish_flash(OtaStatus::Ok, generation as u32);
            true
        }
        Err(e) => {
            let _ = writeln!(log, "[usb-rescue] system refresh stopped: {e:?}");
            let status = match e {
                HalError::NotFound | HalError::Unsupported | HalError::AlreadyMapped => OtaStatus::UnsupportedKind,
                HalError::InvalidArg | HalError::Corrupt => OtaStatus::BadPayload,
                HalError::NoSpace => OtaStatus::PayloadTooLarge,
                _ => OtaStatus::InternalError,
            };
            // The host prints the refusal detail: the HalError variant, counted from 1.
            usb.finish_flash(status, e as u32 + 1);
            false
        }
    }
}

pub(super) fn flash_boot_store(
    blob: KexecRx, bringup: &mut Bringup, usb: &mut Option<UsbConsole>, log: &mut dyn Write,
) -> bool {
    with_console(|slot| *slot = usb.take());
    let reboot = flash_store(blob, bringup, log);
    *usb = with_console(Option::take);
    reboot
}

fn flash_store(mut blob: KexecRx, bringup: &mut Bringup, log: &mut dyn Write) -> bool {
    use makepad_os_core::hal::HalError;
    let _ = apple_wdt::arm_recovery(30);
    let (status, size) = match unpack_store_image(blob.bytes()) {
        Err(e) => {
            let _ = writeln!(log, "[usb-rescue] invalid store image: {e}");
            (OtaStatus::BadPayload, 0)
        }
        Ok(mut image) => match bringup.flash_verified_store_image(match &mut image {
            Cow::Owned(bytes) => bytes,
            Cow::Borrowed(_) => blob.bytes(),
        }) {
            Ok(bytes) => {
                let _ = writeln!(log, "[usb-rescue] flashed {} MiB onto verified MakepadOS-Store; rebooting", bytes >> 20);
                (OtaStatus::Ok, bytes as u32)
            }
            Err(e) => {
                let _ = writeln!(log, "[usb-rescue] flash failed: {e:?}");
                let status = match e {
                    HalError::NotFound | HalError::Unsupported => OtaStatus::UnsupportedKind,
                    HalError::NoSpace => OtaStatus::PayloadTooLarge,
                    HalError::InvalidArg | HalError::Corrupt => OtaStatus::BadPayload,
                    _ => OtaStatus::InternalError,
                };
                (status, 0)
            }
        },
    };
    with_console(|slot| {
        if let Some(usb) = slot { usb.finish_flash(status, size); }
    });
    status == OtaStatus::Ok
}

/// Stores the board's Ethernet OTA key, which the network answers to from the next request on.
pub(in crate::arch::arm64) fn put_ota_key(file: &[u8], key: &OtaKeyText) -> Result<u64, makepad_os_core::hal::HalError> {
    // Nothing may be staged under the old key while it changes.
    let _busy = update::SelfUpdateBusy::take().map_err(|_| HalError::AlreadyMapped)?;
    let new = update::derived_ota_key(key);
    let held = *update::SELF_UPDATE_KEY_MATERIAL.lock();
    // The key also seals the journal and the slots' residents: they change in one commit.
    let ident = boot_store::with_store(|s| {
        // Recovery has not loaded the key in force, which the store still names.
        let old = match (held, read_stored_ota_key(s)) {
            (None, StoredOtaKey::Key(text)) => Some(update::derived_ota_key(&text)),
            _ => held,
        };
        let journal = match old { Some(old) => stored_journal(s, &old)?, None => None };
        match journal {
            Some(r) => s.stage_put_kv(JOURNAL_KEY, &r.seal(&new))?,
            None if s.stat_kv(JOURNAL_KEY)?.is_some() => s.stage_delete_kv(JOURNAL_KEY)?,
            None => {}
        }
        stage_reseal(s, old.as_ref(), &new)?;
        let ident = s.put_kv_ident(OTA_KEY_PATHS[0], file)?;
        s.flush()?;
        Ok(ident)
    })?;
    *update::SELF_UPDATE_KEY_MATERIAL.lock() = Some(new);
    apple_net_ota::use_ota_key(new);
    Ok(ident)
}

/// Writes the one key of a USB-C `StorePut` into the mounted store. Only `/firmware/` keys
/// (the Broadcom images the BT driver loads at boot), a Bluetooth pairing database or
/// controller address the pairing codec accepts (keys exported from macOS, restored without
/// re-pairing; the driver loads them at the next boot) and a first `/etc/ota.key` (six
/// words or 64 hex digits, in force at once) are taken, so a running system's
/// pool, JIT, slot keys and an OTA key it already holds never change under it. The detail is the
/// value length, or the refusing HalError counted from 1.
pub(super) fn store_put(mut blob: KexecRx, log: &mut dyn Write) -> (OtaStatus, u32) {
    let Some((key, data)) = makepad_os_core::ota::split_store_put(blob.bytes()) else { return (OtaStatus::BadPayload, 0) };
    let refused = |log: &mut dyn Write, why: &str| {
        let _ = writeln!(log, "[usb] store put refused: {key}: {why}");
        (OtaStatus::BadPayload, 0)
    };
    let mut ota_key = None;
    match wireless::bt::pairing::check_restored_key(key.as_bytes(), data) {
        Some(Ok(())) => {}
        Some(Err(why)) => return refused(log, why),
        None if key.starts_with("/firmware/") => {}
        None if key.as_bytes() == OTA_KEY_PATHS[0] => {
            let Some(new) = core::str::from_utf8(data).ok().filter(|_| data.len() <= OTA_KEY_FILE_MAX).and_then(canonicalize_ota_key_text) else {
                return refused(log, "an OTA key is six words or 64 hex digits");
            };
            if update::stored_ota_key(update::UpdateCaller::Background, false).is_some_and(|held| held != new) {
                return refused(log, "the board already holds another OTA key");
            }
            ota_key = Some(new);
        }
        None => return refused(log, "not a /firmware/, Bluetooth or /etc/ota.key key"),
    }
    let stored = match ota_key {
        Some(new) => put_ota_key(data, &new).map(|_| ()),
        None => boot_store::with_store(|s| { s.put_kv(key.as_bytes(), data)?; s.flush() }),
    };
    match stored {
        Ok(()) => {
            let _ = writeln!(log, "[usb] stored {key} ({} B)", data.len());
            (OtaStatus::Ok, data.len() as u32)
        }
        Err(e) => {
            let _ = writeln!(log, "[usb] store put {key} failed: {e:?}");
            (OtaStatus::InternalError, e as u32 + 1)
        }
    }
}

/// Powers the cold M4 GPU and builds the `MKPAPL01` handoff envelope (zeroes SAPT, runs
/// `regs::power_on` + `SgxRegs::prepare_boot`, maps all carveout & scanout windows).
fn prepare_gpu_handoff(
    chip: u16,
    reserved: &[DtbMemRegion],
    display: &mut DisplayBringup,
    usb: &mut Option<UsbConsole>,
) -> Result<AppleHandoff, &'static str> {
    let carve = Carveouts::find(reserved)?;
    let mut handoff = AppleHandoff::default();
    handoff.chip_id = u32::from(chip);
    handoff.ttbat_pa = GPTBAT_PA;
    handoff.root_pa = GFX_SHARED_REGION_PA;
    handoff.text_pa = carve.text_pa;
    handoff.data_pa = carve.data_pa;
    handoff.data_size = carve.data_size;
    handoff.sapt_pa = carve.sapt.pa;
    handoff.sapt_entries = carve.sapt.entries;
    handoff.turbo_mode = carve.turbo_mode.unwrap_or(u32::MAX);

    let mut sapt = super::SaptMapping::map(carve.sapt)?;
    let handoff_len = GPTBAT_PA + GPTBAT_SIZE - GFX_HANDOFF_PA;
    let handoff_va = map_ram(GFX_HANDOFF_PA, handoff_len).ok_or("cannot map GPU handoff/GPTBAT")?;
    let data_va = map_ram(carve.data_pa, carve.data_size).ok_or("cannot map GPU firmware data")?;
    let text_va = map_ram(carve.text_pa, UAT_PAGE_SIZE).ok_or("cannot map GPU firmware text")?;

    sapt.clear();
    let ps_gfx = Regs::map(PS_GFX_PA, 4)?;
    let pmp = Regs::map(PMP_REPORT_PA, 0x2_0000)?;
    let before = ps_gfx.read(0)?;
    regs::power_on(&ps_gfx, &pmp, |us| timer::delay_us(u64::from(us)))
        .map_err(|_| "ps_gfx or PMP vote timed out")?;
    jlog!(
        "[apple-jit] GPU powered: ps_gfx {before:#x} -> {:#x}, pmp={:#x}/{:#x}",
        ps_gfx.read(0)?,
        AgxMmio::r64(&pmp, 0x10),
        AgxMmio::r64(&pmp, 0x1900)
    );
    apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_GPU);

    let sgx = Regs::map(SGX_MMIO_BASE, SGX_MMIO_SIZE as u32)?;
    let asc = Regs::map(GFX_ASC_MMIO_BASE, GFX_ASC_MMIO_SIZE as u32)?;
    let sgx_regs = SgxRegs::new(&sgx);
    sgx_regs.prepare_boot().map_err(|_| "sgx does not answer after power-on")?;
    let chip_info = sgx_regs.read_chip_info();
    jlog!(
        "[apple-jit] SGX ready: id={:#x} counts={:#x}/{:#x} clusters={:#x}",
        chip_info[0], chip_info[1], chip_info[2], chip_info[3]
    );

    handoff.sgx_va = sgx.va();
    handoff.sgx_len = SGX_MMIO_SIZE as u32;
    handoff.asc_va = asc.va();
    handoff.asc_len = GFX_ASC_MMIO_SIZE as u32;

    if !handoff.push_window(carve.sapt.pa, sapt.va, carve.sapt.mapped)
        || !handoff.push_window(GFX_HANDOFF_PA, handoff_va, handoff_len)
        || !handoff.push_window(carve.data_pa, data_va, carve.data_size)
        || !handoff.push_window(carve.text_pa, text_va, UAT_PAGE_SIZE)
    {
        return Err("AppleHandoff window table overflow");
    }

    // SGX power and register setup can overlap HDMI link training.
    let wait_start = timer::monotonic_ns();
    while display.hdmi_scanout().is_none() && timer::monotonic_ns().saturating_sub(wait_start) < HDMI_WAIT_NS {
        display.poll();
        if let Some(dev) = usb.as_mut() {
            let _ = dev.poll();
        }
        timer::delay_us(1000);
    }

    let swapchain = display.hdmi_init_swapchain();
    let gpu_vas = BOOT_SURFACE_VAS;
    if let Some(fbs) = swapchain {
        HEADLESS_SWAPCHAIN.store(false, Ordering::Release);
        let mut fb_count = 0u32;
        for (i, gpu_va) in gpu_vas.into_iter().enumerate() {
            let Some(fb) = fbs.get(i).copied().or_else(|| display.hdmi_add_backbuffer(i, GPTBAT_PA_LIMIT)) else {
                jlog!("[apple-jit] HDMI slot {i} unavailable; keeping {fb_count} scanout buffers");
                break;
            };
            let bytes = (u64::from(fb.stride) * u64::from(fb.height)).next_multiple_of(UAT_PAGE_SIZE);
            let va = map_ram(fb.phys_addr, bytes).ok_or("cannot map HDMI scanout buffer")?;
            if !handoff.push_window(fb.phys_addr, va, bytes) {
                return Err("AppleHandoff window table overflow for scanout");
            }
            handoff.fbs[i] = AppleHandoffFb {
                pa: fb.phys_addr,
                va,
                gpu_va,
                width: fb.width,
                height: fb.height,
                stride: fb.stride,
                format: APPLE_FB_FORMAT_BGRA8,
            };
            fb_count += 1;
        }
        let f0 = handoff.fbs[0];
        handoff.fb_count = fb_count;
        *BOOT_FB.lock() = boot_fb(&f0);
        jlog!(
            "[apple-jit] HDMI swapchain ready ({} buffers): {}x{} stride={} fb0={:#x} fb1={:#x}",
            fb_count, f0.width, f0.height, f0.stride, handoff.fbs[0].pa, handoff.fbs[1].pa
        );
    } else {
        HEADLESS_SWAPCHAIN.store(true, Ordering::Release);
        let (width, height) = (3840u32, 2160u32);
        let stride = width * 4;
        let bytes = (u64::from(stride) * u64::from(height)).next_multiple_of(UAT_PAGE_SIZE);
        let order = mm_heap::order_for(bytes as usize, PAGE_SIZE_16K);
        let mut fb_count = 0u32;
        for i in 0..4 {
            let Some(pa) = mm_heap::alloc_frames(order) else {
                if fb_count >= 2 { break; }
                return Err("no memory for headless 4K scanout buffer");
            };
            if pa.checked_add(bytes).is_none_or(|end| end > GPTBAT_PA_LIMIT) {
                mm_heap::free_frames(pa, order);
                if fb_count >= 2 { break; }
                return Err("headless 4K scanout buffer above GPTBAT limit");
            }
            let va = phys_to_virt(pa);
            // SAFETY: freshly allocated exclusive contiguous linear scanout frame.
            unsafe {
                core::ptr::write_bytes(va as *mut u8, 0, bytes as usize);
                apple_hw::dma_sync(va, bytes as usize);
            }
            if !handoff.push_window(pa, va, bytes) {
                mm_heap::free_frames(pa, order);
                if fb_count >= 2 { break; }
                return Err("AppleHandoff window table overflow for headless scanout");
            }
            handoff.fbs[i] = AppleHandoffFb {
                pa,
                va,
                gpu_va: gpu_vas[i],
                width,
                height,
                stride,
                format: APPLE_FB_FORMAT_BGRA8,
            };
            fb_count += 1;
        }
        HEADLESS_FB_COUNT.store(fb_count, Ordering::Release);
        handoff.fb_count = fb_count;
        let f0 = handoff.fbs[0];
        *BOOT_FB.lock() = boot_fb(&f0);
        jlog!("[apple-jit] HDMI not connected; using {fb_count}x private {width}x{height} BGRA8 buffers");
    }

    handoff.mmio_r32_fn = mmio_r32_cb as *const () as usize as u64;
    handoff.mmio_w32_fn = mmio_w32_cb as *const () as usize as u64;
    handoff.mmio_r64_fn = mmio_r64_cb as *const () as usize as u64;
    handoff.mmio_w64_fn = mmio_w64_cb as *const () as usize as u64;
    handoff.hdmi_acquire_fn = hdmi_acquire_cb as *const () as usize as u64;
    handoff.hdmi_present_fn = hdmi_present_cb as *const () as usize as u64;
    handoff.hdmi_release_fn = hdmi_release_cb as *const () as usize as u64;
    handoff.gpu_alloc_16k_fn = gpu_alloc_16k_cb as *const () as usize as u64;
    handoff.gpu_free_16k_fn = gpu_free_16k_cb as *const () as usize as u64;
    handoff.seam_faults_fn = seam_faults_cb as *const () as usize as u64;
    let sink: makepad_os_apple_core::apple_trace::GpuSink = apple_trace::gpu_row;
    let delta = (sink as usize as u64).wrapping_sub(handoff.seam_faults_fn) as i64;
    handoff.gpu_trace_v1_delta = i32::try_from(delta).unwrap_or_default();
    Ok(handoff)
}

extern "C" fn jit_loader_entry(_arg: *mut u8) {
    super::apple_smp::BoardThread::Loader.run(load_jit);
}

extern "C" fn load_jit(_arg: *mut u8) {
    // Before the resident starts, so its own OTA service finds the key too.
    if let Some(key) = load_update_key(!apple_net_ota::key_in_bootargs()) {
        apple_net_ota::use_ota_key(key);
        if on_trial() { resume_trial(&key); }
    } else {
        jlog!("[self-update] PAL status unavailable (EPERM, errno {}): the store holds no OTA key", update::SU_EPERM);
    }
    let launched = update::boot_resident(update::UpdateCaller::Background).map_err(|e| {
        jlog!("[apple-jit] this slot's resident is refused: {e:?}");
        "refused"
    }).and_then(|resident| {
        jit_image_load::verify_resident(&resident)?;
        jit_image_load::start_jit_host_from_store(resident.key, jit_image_load::Splash::Boot)
    });
    match launched {
        Ok(tid) => {
            apple_wdt::ui_progress();
            jlog!("[apple-jit] makepad-jit launched (tid={tid})");
        }
        Err(e) => {
            jlog!("[apple-jit] FAILED to launch the resident: {e}");
        }
    }
    JIT_LAUNCH_DONE.store(true, Ordering::Release);
    wake_house();
}

static SMC_SAMPLES: SmcSamples = SmcSamples::new();
static SMC_SESSION: RacyCell<Option<SmcTelemetry>> = RacyCell::new(None);
const _: () = {
    const fn require_send<T: Send + 'static>() {}
    require_send::<SmcTelemetry>();
};

fn wake_smc(word: *const u32) {
    sched_arm64::futex_wake(word, 1);
}

fn start_smc(slot: &mut Option<SmcTelemetry>) {
    if slot.is_none() { return; }
    // A preference alone would let core 0 steal a slow mailbox transaction.
    let Some(cpu) = psci::online_cpus().find(|&c| c != 0 && psci::role(c) == CoreRole::OsJit && !psci::is_big(c)) else {
        jlog!("[smc] no secondary E core, continuing on apple-house");
        return;
    };
    // SAFETY: the sole housekeeping thread transfers only the telemetry session once, before spawn.
    unsafe { *SMC_SESSION.get() = slot.take(); }
    if !SMC_SAMPLES.start(|| {
        sched_arm64::spawn_kernel_thread(apple_smc_entry, core::ptr::null_mut(), Some(cpu)).is_some()
    }) {
        // SAFETY: failed spawn never published a worker.
        *slot = unsafe { (*SMC_SESSION.get()).take() };
        jlog!("[smc] cannot spawn apple-smc, continuing on apple-house");
    }
}

fn refresh_smc(slot: &mut Option<SmcTelemetry>, sec: u64, log: &mut apple_hw::ThermalLog) {
    let Some(smc) = slot.as_mut() else { return };
    match smc.refresh() {
        Ok(()) => {
            log.note(sec, &mut apple_hw::LogWriter);
            // The CPU cap follows the die whether or not anyone asks for telemetry.
            let (hottest_mc, _, read_ns) = apple_hw::smc_readings();
            crate::drv::power::feed_package_temperature(hottest_mc, read_ns, timer::monotonic_ns());
        }
        Err(e) => {
            jlog!("[smc] {e}");
            if let Err(qe) = smc.quiesce() {
                jlog!("[smc] quiesce after error failed: {qe}");
            }
            *slot = None;
            apple_hw::forget_smc_readings();
            crate::drv::power::feed_package_temperature(i32::MIN, 0, timer::monotonic_ns());
        }
    }
}

extern "C" fn apple_smc_entry(_arg: *mut u8) {
    let name = b"apple-smc";
    sched_arm64::thread_set_name(name.as_ptr(), name.len());
    // A transaction's 10 ms reply deadline includes time spent descheduled.
    sched_arm64::thread_set_sched(makepad_os_core::abi::SCHED_CLASS_UI, makepad_os_core::abi::CORE_PREF_ANY);
    let mut log = apple_hw::ThermalLog::new();
    while SMC_SAMPLES.next(|word, seen| { sched_arm64::futex_wait(word, seen, -1); }) {
        // SAFETY: next acquired the request. Only this worker accesses the session until finish.
        let slot = unsafe { &mut *SMC_SESSION.get() };
        refresh_smc(slot, timer::monotonic_ns() / 1_000_000_000, &mut log);
        if slot.is_none() { break; }
    }
    SMC_SAMPLES.finish(wake_smc);
}

fn stop_smc(slot: &mut Option<SmcTelemetry>) {
    if slot.is_some() { return; }
    if !SMC_SAMPLES.close_and_drain(timer::monotonic_ns, wake_smc, |word, seen, left| {
        sched_arm64::futex_wait(word, seen, left);
    }) {
        jlog!("[smc] worker still active, resetting without DMA teardown");
        apple_wdt::reboot_now(1);
    }
    // SAFETY: the worker has released the session or was never started. Only one thread stops it.
    *slot = unsafe { (*SMC_SESSION.get()).take() };
}

extern "C" fn apple_svc_entry(_arg: *mut u8) {
    super::apple_smp::BoardThread::Service.run(service);
}

/// The latency-bound devices: display, input, Bluetooth, USB hosts, the PCIe owner and the CPU
/// clocks, whose rises a waking thread waits for. It runs
/// when an interrupt or a caller wakes it, or at the deadline a source named. Housekeeping is
/// `apple-house`'s, so none of it delays a frame or a key.
extern "C" fn service(_arg: *mut u8) {
    // Ahead of CPU-bound Relax JIT workers on core 0.
    sched_arm64::thread_set_sched(
        makepad_os_core::abi::SCHED_CLASS_UI,
        makepad_os_core::abi::CORE_PREF_ANY,
    );
    let _ = apple_wdt::arm_recovery(30);

    // SAFETY: `SVC_BUNDLE` was populated once before scheduling started and is taken once here.
    let Some(mut bundle) = (unsafe { (*SVC_BUNDLE.get()).take() }) else {
        jlog!("[apple-jit] missing service bundle");
        return;
    };
    // The first scheduled pass hands the NICs to apple-eth before any PAL traffic.
    if super::apple_smp::scheduler_ready() { bundle.bringup.poll_net(&mut apple_hw::LogWriter); }
    apple_wdt::service_progress();
    // SAFETY: `apple-house`, the only other user, does not run yet.
    unsafe { *SMC_PASS.get() = bundle.smc.take(); }
    if sched_arm64::spawn_kernel_thread(apple_house_entry, core::ptr::null_mut(), Some(0)).is_none() {
        jlog!("[apple-jit] cannot spawn apple-house; rebooting to Stage-1");
        apple_wdt::reboot_now(1);
    }

    let mut last_sec = timer::monotonic_ns() / 1_000_000_000;
    let mut input_folded = (0, 0);
    let mut hid_batch = Vec::<VirtioInputEvent>::with_capacity(64);
    loop {
        let sleep_seq = SVC_SLEEP_WORD.load(Ordering::Acquire);
        SVC_DEADLINE.store(u64::MAX, Ordering::Relaxed);
        apple_wdt::service_progress();
        super::super::apple_cpu_dvfs::service();
        apple_trace::sample(Event::Service, 1);
        let mut stage = apple_trace::TRACE.active().then(timer::monotonic_ns);
        if TEARDOWN.advance(Teardown::Final) { finish_reboot(bundle); }
        let blob = FLASH_BLOB.lock().take();
        if let Some(blob) = blob {
            if flash_store(blob, &mut bundle.bringup, &mut apple_hw::LogWriter) { request_reboot(); }
            apple_wdt::service_progress();
            SVC_EXCLUSIVE.store(false, Ordering::Release);
            // The console owes its host the verdict.
            wake_house();
        }

        service_display(&mut bundle.display);
        apple_trace::stage(Event::Dcp, &mut stage);

        let sec = timer::monotonic_ns() / 1_000_000_000;
        let second_tick = sec != last_sec;
        last_sec = sec;
        bundle.bringup.tick(second_tick, &mut apple_hw::LogWriter);
        if bundle.bringup.take_net_reboot() {
            jlog!("[apple-jit] reboot requested over Ethernet OTA");
            request_reboot();
        }
        if second_tick {
            let now = INPUT_QUEUE.lock().counters();
            if now != input_folded {
                input_folded = now;
                jlog!("[apple-jit] input consumer behind: {} records coalesced, {} autorepeats dropped since boot", now.0, now.1);
            }
        }
        hid_batch.clear();
        bundle.bringup.drain_input_events(&mut hid_batch);
        if !hid_batch.is_empty() {
            apple_trace::sample(Event::Input, hid_batch.len());
            let mut q = INPUT_QUEUE.lock();
            for ev in hid_batch.drain(..) {
                q.push(HidRecord(ev));
            }
            drop(q);
            INPUT_SEQ.fetch_add(1, Ordering::Release);
            sched_arm64::futex_wake(INPUT_SEQ.as_ptr(), 1);
        }

        apple_trace::stage(Event::Devices, &mut stage);
        // Device interrupts, presented frames, mode requests and PAL USB jobs wake us earlier.
        // The whole second is for DART faults and link state.
        let now = timer::monotonic_ns();
        let nap_ns = Deadline::NEVER.at(SVC_DEADLINE.load(Ordering::Relaxed)).at((sec + 1) * 1_000_000_000)
            .sleep_ns(now, service_clocks());
        if nap_ns != 0 {
            sched_arm64::futex_wait(SVC_SLEEP_WORD.as_ptr(), sleep_seq, nap_ns as i64);
        }
        apple_trace::stage(Event::Sleep, &mut stage);
    }
}

/// The last steps of a reboot, on core 0 with every worker stopped.
fn finish_reboot(mut bundle: Box<SvcBundle>) -> ! {
    let _ = apple_wdt::arm_recovery(5);
    // A NIC restart may have started the worker again just before the latch closed.
    stop_eth();
    // Close admission while slow frames can still complete on other CPUs.
    super::apple_video::drain_resident_calls();
    super::apple_avd_hw::drain_resident_calls();
    // The pinned service thread must be the last thread executing on CPU 0.
    let _ = Arm64::disable_irqs();
    bundle.bringup.park_cpus(false, None);
    if !boot_store::store_idle() {
        jlog!("[apple-jit] store still in use after stop; resetting without DMA teardown");
        apple_wdt::reboot_now(1);
    }
    bundle.bringup.quiesce_io();
    #[cfg(any(feature = "board-apple", feature = "video-selftest"))]
    super::apple_video::quiesce_resident_pipeline();
    #[cfg(any(feature = "board-apple", feature = "avd-selftest"))]
    super::apple_avd_hw::quiesce_resident_decoder();
    if let Some(usb) = with_console(Option::take) {
        let _ = usb.quiesce();
    }
    boot_store::flush_store();
    let _ = bundle.bringup.shutdown_store(&mut apple_hw::LogWriter);
    // SAFETY: `apple-house` returned the session before the latch reached `Drained`.
    if let Some(mut smc) = unsafe { (*SMC_PASS.get()).take() } {
        let _ = smc.quiesce();
    }
    super::super::apple_cpu_dvfs::teardown_for_kexec(&mut apple_hw::LogWriter);
    apple_wdt::reboot_now(1);
}

fn nap(ns: i64) {
    let word = AtomicU32::new(0);
    sched_arm64::futex_wait(word.as_ptr(), 0, ns);
}

/// How long `apple-svc` may take to reach the end of its pass and take the machine down.
const SVC_YIELD_NS: u64 = 2_000_000_000;

/// Closes admission, stops the workers within their bounds and hands the machine to `apple-svc`.
/// Whatever does not stop in time ends in a reset without DMA teardown.
fn reboot(mut smc: Option<SmcTelemetry>) -> ! {
    // From here on the console is polled.
    apple_hw::arm_console_tx(false);
    media::disarm(Engine::UsbConsole);
    with_console(|slot| { if let Some(usb) = slot { let _ = usb.set_irq(false); } });
    TEARDOWN.advance(Teardown::Closed);
    jlog!("[apple-jit] flushing USB console and restarting to Stage-1");
    let flush_start = timer::monotonic_ns();
    while timer::monotonic_ns().saturating_sub(flush_start) < 20_000_000 {
        uart8250::try_drain(256);
        with_console(|slot| { if let Some(usb) = slot { let _ = usb.poll(); } });
        timer::delay_us(200);
    }
    // Covers every bound below.
    let _ = apple_wdt::arm_recovery(8);
    stop_eth();
    stop_smc(&mut smc);
    // SAFETY: `apple-svc` looks at the cell only once the latch reaches `Final`.
    unsafe { *SMC_PASS.get() = smc; }
    TEARDOWN.advance(Teardown::Drained);
    wake_svc();
    let end = timer::monotonic_ns().saturating_add(SVC_YIELD_NS);
    while !TEARDOWN.reached(Teardown::Final) {
        if timer::monotonic_ns() >= end {
            jlog!("[apple-jit] apple-svc did not yield; resetting without DMA teardown");
            apple_wdt::reboot_now(1);
        }
        nap(1_000_000);
    }
    // `apple-svc` owns the machine and the watchdog bounds it.
    loop { nap(1_000_000_000); }
}

/// Everything that may be slow or runs by the second: the watchdog feed, the boot trial, video
/// rail release, telemetry, the USB console, OTA store writes and the way into a
/// reboot.
extern "C" fn apple_house_entry(_arg: *mut u8) {
    let name = b"apple-house";
    sched_arm64::thread_set_name(name.as_ptr(), name.len());
    // Below `apple-svc` on the same core. Aging bounds its wait behind busy UI threads.
    sched_arm64::thread_set_sched(makepad_os_core::abi::SCHED_CLASS_INTERACTIVE, makepad_os_core::abi::CORE_PREF_ANY);
    // SAFETY: `apple-svc` filled the cell before it spawned this thread.
    let mut smc = unsafe { (*SMC_PASS.get()).take() };

    let joined = super::apple_smp::scheduler_ready();
    if !joined { super::apple_smp::report_secondary_faults(&mut apple_hw::LogWriter); }
    let retry = super::apple_smp::record_startup(joined, &mut apple_hw::LogWriter);
    if joined {
        jlog!("[apple-jit] starting the stored resident ...");
        if sched_arm64::spawn_kernel_thread(jit_loader_entry, core::ptr::null_mut(), None).is_none() {
            jlog!("[apple-jit] FAILED to spawn jit-loader thread");
        }
        start_smc(&mut smc);
    } else if retry {
        jlog!("[smp] incomplete scheduler join. Retrying with a hardware restart");
        reboot(smc);
    } else {
        jlog!("[smp] incomplete scheduler join. Holding in USB recovery");
    }

    let launch_start_ns = timer::monotonic_ns();
    let mut stall_logged = !joined;
    let mut unproven = joined;
    let mut last_sec = launch_start_ns / 1_000_000_000;
    let mut thermal_log = apple_hw::ThermalLog::new();
    let mut trial_error = None;
    let mut console = ConsolePace::new(house_word());
    let mut timed_out = false;
    let mut settling = 0u32;
    let mut rails_tried = 0;
    loop {
        HOUSE_WAKE.begin_pass();
        uart8250::try_drain(256);
        let now = timer::monotonic_ns();
        if !stall_logged && !JIT_LAUNCH_DONE.load(Ordering::Acquire) && now.saturating_sub(launch_start_ns) >= 8_000_000_000 {
            stall_logged = true;
            let mut msg = String::with_capacity(256);
            sched_arm64::diag_summary(&mut msg);
            jlog!("[apple-jit] jit-loader stall after {} ms: {msg}", now.saturating_sub(launch_start_ns) / 1_000_000);
        }
        let console_reboot = console.poll(timed_out);
        if console_reboot { jlog!("[apple-jit] reboot requested over the USB-C console"); }
        if console_reboot { REBOOT_REQUESTED.store(true, Ordering::Release); }
        // A store image being written ends in a reboot of its own.
        if REBOOT_REQUESTED.load(Ordering::Acquire) && !SVC_EXCLUSIVE.load(Ordering::Acquire) {
            // Somebody asked for this restart: it is no sign of a bad boot.
            if unproven { record_starts(0); }
            reboot(smc);
        }
        let job = OTA_JOB.lock().take();
        if let Some(job) = job {
            publish_ota_result(job.run());
        }
        let budget_ms = update::KEXEC_REQUEST.swap(0, Ordering::AcqRel);
        if budget_ms != 0 {
            let armed = arm_trial(budget_ms);
            update::answer_kexec(armed.err().unwrap_or(0));
            if armed.is_ok() {
                if unproven { record_starts(0); }
                reboot(smc);
            }
        }

        let sec = timer::monotonic_ns() / 1_000_000_000;
        let second_tick = sec != last_sec;
        last_sec = sec;
        if second_tick && !SVC_EXCLUSIVE.load(Ordering::Acquire) {
            if on_trial() && update::trial_expired() {
                jlog!("[self-update] the trial boot did not commit in time; restarting");
                reboot(smc);
            }
            if !joined {
                // In USB recovery there is no compositor to report progress.
                let _ = apple_wdt::arm_recovery(30);
            } else if core::mem::take(&mut console.progress) || JIT_LAUNCH_DONE.load(Ordering::Acquire) {
                apple_wdt::kick_jit();
            }
        }
        let mut retry_rails = second_tick;
        if second_tick || trial_error.is_none() { commit_trial(&mut trial_error); }
        if second_tick {
            // WD1 is only fed while the UI, the store, the GPU and the devices make progress, so
            // having come this far says enough. A headless machine may show no frame at all.
            if unproven && now.saturating_sub(launch_start_ns) >= STABLE_BOOT_NS {
                unproven = false;
                record_starts(0);
            }
            crate::drv::mailbox::check(timer::monotonic_ns());
            let asked = pal_arm64::TELEMETRY_ASKED_NS.load(Ordering::Relaxed);
            if smc_sample_due(sec, asked, timer::monotonic_ns()) {
                if smc.is_some() {
                    refresh_smc(&mut smc, sec, &mut thermal_log);
                } else {
                    SMC_SAMPLES.request(wake_smc);
                }
            }
        } else if let Some(at) = super::apple_video::rail_release_ns().filter(|&at| at <= now && at != rails_tried) {
            // Once per deadline: a release that PMP holds up is tried again every second.
            rails_tried = at;
            retry_rails = true;
        }
        // PMP's outbox must drain while the encoder is idle too, and its rail votes must go.
        super::apple_video::service_resident_pmp(second_tick);
        settling = match super::apple_video::pmp_has_pending_release() {
            true if retry_rails => VIDEO_SETTLE_PASSES,
            true => settling.saturating_sub(1),
            false => 0,
        };

        note_clock_demand();
        let now = timer::monotonic_ns();
        let work = HouseWork {
            console_busy: console.busy(), console_present: console.present, console_irq_live: console.irq.stands_in(console.busy(), now),
            settling: settling != 0,
        };
        let mut next = house_deadline(now, work);
        if let Some(at) = super::apple_video::rail_release_ns().filter(|&at| at != rails_tried) { next = next.at(at); }
        let nap_ns = next.sleep_ns(now, house_policy::GUARD_NS);
        // Everything that woke the thread since the pass began, or a line that fired in it, skips the wait.
        timed_out = false;
        HOUSE_WAKE.wait_device(|| {}, || { console.arm(); console.has_news() }, |word, armed| {
            timed_out = sched_arm64::futex_wait(word, armed, nap_ns.max(1) as i64) == -110;
        });
        apple_hw::arm_console_tx(false);
    }
}

/// The word `apple-house` parks on, for an interrupt that adds one to it: on an armed word that
/// is a whole notification. On any other it is none, so the thread arms the line and looks for
/// its interrupt in [`ServiceWake::wait_device`]. Only `apple-house` calls this, before a pass.
fn house_word() -> &'static AtomicU32 {
    let mut word: *const u32 = core::ptr::null();
    // A notification in between skips the closure, and the next round starts after it.
    while word.is_null() { HOUSE_WAKE.wait(|at, _| word = at); }
    // SAFETY: the word is a field of the static `HOUSE_WAKE`.
    unsafe { AtomicU32::from_ptr(word.cast_mut()) }
}

/// The console port's interrupt, which wakes `apple-house`. The port raises it only while that
/// thread serves it: stage 1, the boot loop, a reboot and a fatal flush poll. One event that only
/// the pass of the next second found, or [`house_policy::DOUBT_LIMIT`] wakes for nothing, and the
/// port is polled for good.
struct ConsoleIrq {
    lines: Vec<u32>,
    word: &'static AtomicU32,
    trust: IrqTrust,
    routed: bool,
    armed: bool,
    seen: u32,
    /// What the last wake found, for the storm guard.
    useful: bool,
}

impl ConsoleIrq {
    fn new(word: &'static AtomicU32) -> Self {
        Self { lines: Vec::new(), word, trust: IrqTrust::new(true, timer::monotonic_ns()), routed: false, armed: false, seen: 0, useful: true }
    }

    /// The interrupts came to more since the last look.
    fn fired(&self) -> bool { self.routed && media::hits(Engine::UsbConsole) != self.seen }

    fn take_fired(&mut self) -> bool {
        let fired = self.fired();
        if fired { (self.seen, self.armed) = (media::hits(Engine::UsbConsole), false); }
        fired
    }

    /// Opens the port's interrupt once external interrupts are on.
    fn route(&mut self, usb: &mut UsbConsole) {
        if self.routed || self.trust.is_off() || sched_arm64::thread_current() == 0 || !media::ready() { return; }
        self.lines = core::mem::take(&mut usb.irq_lines);
        if self.lines.is_empty() { return self.trust.give_up(); }
        self.routed = media::register_engine(Engine::UsbConsole, &self.lines, Some(self.word));
        if !self.routed || usb.set_irq(true).is_err() { self.close(usb, "cannot be routed"); }
    }

    fn close(&mut self, usb: &mut UsbConsole, why: &str) {
        media::disarm(Engine::UsbConsole);
        let _ = usb.set_irq(false);
        self.trust.give_up();
        (self.routed, self.armed) = (false, false);
        jlog!("[irq] USB console {:#x?} {why}; polling", self.lines);
    }

    /// Weighs a pass. `woken`: the line had fired when it began. `timed_out`: nothing woke it.
    fn judge(&mut self, usb: &mut UsbConsole, woken: bool, timed_out: bool, work: bool) {
        if !self.routed { return; }
        let armed = self.armed;
        let woken = woken || self.take_fired();
        if work && !woken && armed && timed_out { return self.close(usb, "missed an event"); }
        self.useful = work || !woken;
        match self.trust.judge(woken, work, timer::monotonic_ns()) {
            Verdict::Same => {}
            Verdict::Live => jlog!("[irq] USB console live on {:#x?}", self.lines),
            Verdict::Off => self.close(usb, "contradicts the port"),
        }
    }

    /// The line may stand in for polling a port that is `busy`, or that nobody is on.
    fn stands_in(&self, busy: bool, now: u64) -> bool { self.trust.interval(busy, now) >= house_policy::GUARD_NS }
}

/// Rail release takes PMP's answer: while one is under way, this many quick passes follow its
/// deadline and each second's.
const VIDEO_SETTLE_PASSES: u32 = 3;

/// The console device port, served on its interrupt, or polled as fast as its session needs.
struct ConsolePace {
    irq: ConsoleIrq,
    /// Its terminal is open and has all the text: new text wakes the thread.
    awaits_log: bool,
    /// [`apple_hw::log_appends`] when the last pass began.
    log_seen: u32,
    present: bool,
    /// The upload moved since the last watchdog feed.
    progress: bool,
    /// Address, configuration, terminal and upload state as of the last pass.
    state: (bool, bool, bool, usize),
    changed_ns: u64,
    active: bool,
}

impl ConsolePace {
    /// Keeps the fast pace after a change, for the rest of an enumeration.
    const LINGER_NS: u64 = 5_000_000_000;

    fn new(word: &'static AtomicU32) -> Self {
        Self {
            irq: ConsoleIrq::new(word), awaits_log: false, log_seen: 0, present: false, progress: false,
            state: (false, false, false, 0), changed_ns: 0, active: false,
        }
    }

    /// Before the thread sleeps: its interrupt and the log may wake it.
    fn arm(&mut self) {
        let irq = &mut self.irq;
        if irq.routed && !irq.armed {
            irq.armed = media::arm_after(Engine::UsbConsole, irq.useful);
            irq.trust.set_armed(irq.armed);
            if !irq.armed { with_console(|slot| { if let Some(usb) = slot { irq.close(usb, "is masked as a fault"); } }); }
        }
        apple_hw::arm_console_tx(self.awaits_log);
    }

    /// Something came between the pass and [`Self::arm`].
    fn has_news(&self) -> bool { self.irq.fired() || self.awaits_log && apple_hw::log_appends() != self.log_seen }

    fn busy(&self) -> bool { self.active || (self.changed_ns != 0 && timer::monotonic_ns().saturating_sub(self.changed_ns) < Self::LINGER_NS) }

    /// Services the port. True when its host asked for a reboot. `timed_out`: nothing woke the pass.
    fn poll(&mut self, timed_out: bool) -> bool {
        self.log_seen = apple_hw::log_appends();
        let mut put = None;
        let mut reboot = false;
        let flash = with_console(|slot| {
            let usb = slot.as_mut()?;
            self.present = true;
            self.irq.route(usb);
            let (woken, events) = (self.irq.take_fired(), usb.events());
            // A port on its interrupt gets one pass for each, an upload too.
            let result = if self.irq.trust.is_live() { usb.poll_once() } else { usb.poll() };
            self.irq.judge(usb, woken, timed_out, usb.events() != events);
            // A failing port logs in every pass, which must not make the next one.
            self.awaits_log = result.is_ok() && usb.awaits_log();
            if let Err(e) = result { jlog!("[usb] console error in JIT mode: {e}"); }
            let state = (usb.high_speed(), usb.configured(), usb.terminal_open(), usb.upload_remaining());
            self.progress |= state.3 != self.state.3;
            if state != self.state { self.changed_ns = timer::monotonic_ns().max(1); }
            self.state = state;
            self.active = state.2 || state.3 != 0 || usb.receiving_blob();
            put = usb.store_put.take();
            reboot = core::mem::take(&mut usb.reboot);
            usb.flash_store.take()
        });
        if let Some(blob) = flash {
            SVC_EXCLUSIVE.store(true, Ordering::Release);
            *FLASH_BLOB.lock() = Some(blob);
            wake_svc();
        }
        if let Some(blob) = put {
            let (status, detail) = store_put(blob, &mut apple_hw::LogWriter);
            with_console(|slot| if let Some(usb) = slot {
                usb.finish_put(status, detail);
                // No event announces the verdict.
                if let Err(e) = usb.poll_once() { jlog!("[usb] console error in JIT mode: {e}"); }
            });
        }
        reboot
    }
}

/// Promotes a trial slot. Presentation, first frame and verification arrive in any order, so
/// every pass looks, and after an error the next second. A trial with a deadline is a self-update's:
/// its resident commits it through the PAL once its health gate passed, and a frame says less.
fn commit_trial(trial_error: &mut Option<makepad_os_core::hal::HalError>) {
    let pending = AB_PENDING_SLOT.load(Ordering::Acquire);
    if pending & AB_PRESENTED == 0 || trial_commits_itself() || !makepad_os_core::abi::boot_can_commit_stable(true, pal_arm64::app_first_frame_seen(),
        pal_arm64::app_verified(), pal_arm64::app_unhealthy())
    {
        return;
    }
    let slot = pending & !AB_PRESENTED;
    match confirm_trial(slot) {
        Ok(()) => jlog!("[boot-ab] committed slot {} after live WM frame", slot as char),
        Err(e) if *trial_error != Some(e) => {
            *trial_error = Some(e);
            jlog!("[boot-ab] slot {} confirmation pending: {e:?}, retrying (uncertain writes require remount)", slot as char);
        }
        Err(_) => {}
    }
}

/// `resume_trial` found the budget of a self-update's trial, before the resident started.
fn trial_commits_itself() -> bool { update::TRIAL_DEADLINE_NS.load(Ordering::Acquire) != 0 }

/// finish_trial rechecks both slots under the store lock. After an uncertain superblock write
/// the store refuses further mutations until remount.
fn confirm_trial(slot: u8) -> Result<(), HalError> {
    let key = *update::SELF_UPDATE_KEY_MATERIAL.lock();
    let confirmed = boot_store::with_store(|s| {
        // The other of the two callers was first.
        if !on_trial() { return Ok(()); }
        if !s.device().is_persistent() { return Err(HalError::Unsupported); }
        let journal = match key { Some(key) => stored_journal(s, &key)?.zip(Some(key)), None => None };
        finish_trial_with(s, slot, TrialOutcome::Confirm, |s| {
            // The journal of this very trial moves with the slot keys. Another one follows them
            // when it is read.
            if let Some((mut r, key)) = journal {
                if r.pending_slot() == slot - b'A' && Some(r.pending_sha256()) == running_kernel_digest() && r.confirm_healthy().is_ok() {
                    s.stage_put_kv(JOURNAL_KEY, &r.seal(&key))?;
                }
            }
            if s.stat_kv(TRIAL_TIMEOUT_KEY)?.is_some() { s.stage_delete_kv(TRIAL_TIMEOUT_KEY)?; }
            Ok(())
        })?;
        AB_PENDING_SLOT.store(0, Ordering::Release);
        Ok(())
    });
    if confirmed.is_ok() { update::TRIAL_DEADLINE_NS.store(0, Ordering::Release); }
    confirmed
}

/// The update journal, sealed with the OTA key. Not `SELF_UPDATE_KEY`, whose presence stops the
/// updates of older kernels in the other slot.
pub(in crate::arch::arm64) const JOURNAL_KEY: &[u8] = b"/boot/self_update.bin";
/// SHA-256 of the slot image this kernel runs, for the slot in `update::BOOTED`.
static RUNNING_DIGEST: IrqSpinLock<Option<[u8; 32]>, Arm64> = IrqSpinLock::new(None);
/// Snapshot and SHA-256 of each slot's image as last read.
static SLOT_DIGESTS: IrqSpinLock<[Option<(KvSnapshot, [u8; 32])>; 2], Arm64> = IrqSpinLock::new([None; 2]);

pub(in crate::arch::arm64) fn running_kernel_digest() -> Option<[u8; 32]> { *RUNNING_DIGEST.lock() }

/// The key that seals this board's journal and slot records: its stored OTA key.
fn load_update_key(mint: bool) -> Option<[u8; 32]> {
    let key = update::derived_ota_key(&update::stored_ota_key(update::UpdateCaller::Background, mint)?);
    *update::SELF_UPDATE_KEY_MATERIAL.lock() = Some(key);
    Some(key)
}

fn stored_journal(s: &mut Store<'static, boot_store::StoreDev>, key: &[u8; 32]) -> Result<Option<SelfUpdateRecord>, HalError> {
    let mut sealed = [0; SelfUpdateRecord::SIZE + 32];
    match s.get_kv(JOURNAL_KEY, &mut sealed) {
        Ok(n) => Ok(SelfUpdateRecord::unseal(&sealed[..n], key)),
        Err(HalError::NotFound | HalError::InvalidArg | HalError::Corrupt) => Ok(None),
        Err(e) => Err(e),
    }
}

fn slot_kernel(slot: u8) -> Result<SlotKernel, HalError> {
    let index = usize::from(slot - b'A');
    boot_store::with_store(|s| {
        let snap = s.snapshot_kv(slot_image_key(slot))?;
        let known = SLOT_DIGESTS.lock()[index].filter(|(of, _)| *of == snap);
        let sha256 = match known {
            Some((_, sha256)) => sha256,
            None => Sha256::digest(&pal_arm64::read_store_value(s, slot_image_key(slot))?),
        };
        SLOT_DIGESTS.lock()[index] = Some((snap, sha256));
        Ok(SlotKernel { slot: slot - b'A', sha256, len: u64::from(snap.byte_len) })
    })
}

/// The journal as this board's slot keys have it: they are what a boot goes by.
pub(in crate::arch::arm64) fn read_journal(caller: update::UpdateCaller, key: &[u8; 32]) -> Result<SelfUpdateRecord, i32> {
    let read = || {
        let (stored, active, pending) = caller.with_store(|s| {
            let mut slot = |key| {
                let mut b = [0; 16];
                match s.get_kv(key, &mut b) {
                    Ok(n) => parse_slot_byte(&b[..n]).map(Some).ok_or(HalError::Corrupt),
                    Err(HalError::NotFound) => Ok(None),
                    Err(e) => Err(e),
                }
            };
            let (active, pending) = (slot(AB_ACTIVE_KEY)?, slot(AB_PENDING_KEY)?);
            Ok((stored_journal(s, key)?, active, pending))
        })?;
        let active = slot_kernel(active.ok_or(HalError::NotFound)?)?;
        SelfUpdateRecord::from_slot_keys(stored, active, pending.map(slot_kernel).transpose()?).map_err(|_| HalError::Corrupt)
    };
    read().map_err(|e| -pal_arm64::errno(e))
}

pub(in crate::arch::arm64) fn check_page_size(image: &[u8]) -> Result<(), i32> {
    makepad_os_core::kernel_verify::verify_arm64_kernel_image_for_page_size(image, PAGE_SIZE_16K as u64).map(|_| ()).map_err(|e| {
        jlog!("[self-update] not a kernel for this board: {e:?}");
        StageReject::BadImage(e).errno()
    })
}

/// Hands the staged slot to the next boots as a trial. The devices and cores this kernel runs
/// cannot be handed to another one, so the way into the trial is a restart.
fn arm_trial(budget_ms: u32) -> Result<(), i32> {
    if SVC_EXCLUSIVE.load(Ordering::Acquire) { return Err(-update::SU_EBUSY); }
    let key = update::SELF_UPDATE_KEY_MATERIAL.lock().ok_or(-update::SU_EPERM)?;
    let mut r = read_journal(update::UpdateCaller::Background, &key)?;
    if r.phase() != UpdatePhase::Verified { return Err(-update::SU_ENOENT); }
    let slot = r.pending_slot();
    let letter = b'A' + slot;
    let image = boot_store::with_store(|s| pal_arm64::read_store_value(s, slot_image_key(letter))).map_err(|e| -pal_arm64::errno(e))?;
    check_stage_image(KernelImageKind::Arm64Image, &image, &r.pending_sha256()).map_err(|e| e.errno())?;
    check_page_size(&image)?;
    if r.arm_trial(1).is_err() || r.on_boot_start() != BootDecision::BootTrial(slot) { return Err(-update::SU_EIO); }
    boot_store::with_store(|s| {
        if !s.device().is_persistent() { return Err(HalError::Unsupported); }
        // The store was free since the journal was read: a slot pushed meanwhile has its own trial.
        if s.stat_kv(AB_PENDING_KEY)?.is_some() || update::running_slot() == Some(slot) { return Err(HalError::AlreadyMapped); }
        let mut active = [0; 16];
        let n = s.get_kv(AB_ACTIVE_KEY, &mut active)?;
        let fallback = other_slot(letter);
        if parse_slot_byte(&active[..n]) != Some(fallback) || s.stat_kv(slot_image_key(fallback))?.is_none() { return Err(HalError::InvalidArg); }
        s.stage_put_kv(JOURNAL_KEY, &r.seal(&key))?;
        s.stage_put_kv(TRIAL_TIMEOUT_KEY, &update::trial_budget(budget_ms, r.generation()))?;
        s.stage_put_kv(AB_PENDING_KEY, &[letter])?;
        s.stage_put_kv(AB_TRIES_KEY, b"3")?;
        s.stage_put_kv(AB_SEEN_KEY, b"3")?;
        s.commit()?;
        s.flush()
    }).map_err(|e| -pal_arm64::errno(e))?;
    jlog!("[self-update] slot {} on trial from the next boot, {budget_ms} ms to commit", letter as char);
    Ok(())
}

/// The deadline [`arm_trial`] promised. A trial another updater started has none.
fn resume_trial(key: &[u8; 32]) {
    let Ok(r) = read_journal(update::UpdateCaller::Background, key) else { return };
    let _ = boot_store::with_store(|s| {
        if stored_journal(s, key)?.as_ref() == Some(&r) { update::start_trial_deadline(s, r.generation()); }
        Ok(())
    });
}

/// The PAL's commit: the running trial of a self-update, or once more the slot it already
/// committed. A trial another updater started waits for its first frame ([`commit_trial`]).
pub(in crate::arch::arm64) fn commit_booted() -> Result<u32, OtaStatus> {
    let pending = AB_PENDING_SLOT.load(Ordering::Acquire) & !AB_PRESENTED;
    if pending != 0 {
        if !trial_commits_itself() { return Err(OtaStatus::BadSignature); }
        confirm_trial(pending).map_err(update::storage_error)?;
        return Ok(u32::from(pending - b'A'));
    }
    let running = update::BOOTED.lock().map(|t| t.slot).ok_or(OtaStatus::BadSignature)?;
    let mut b = [0; 16];
    let active = boot_store::with_store(|s| s.get_kv(AB_ACTIVE_KEY, &mut b)).map_err(update::storage_error)?;
    if parse_slot_byte(&b[..active]) == Some(b'A' + running) { Ok(u32::from(running)) } else { Err(OtaStatus::BadSignature) }
}

/// Store work the Ethernet OTA responder asks for. `apple-house` runs it, so neither packets
/// nor frames wait for the SSD.
pub(super) enum OtaJob {
    /// Writes a kernel into the inactive slot (0 or 1) and arms its trial of `tries` boots.
    StageSlot { image: KexecRx, slot: u8, tries: u8 },
    /// The next boot stays in recovery, once.
    HoldRecovery,
}

static OTA_JOB: IrqSpinLock<Option<OtaJob>, Arm64> = IrqSpinLock::new(None);
/// `1 << 63 | status << 32 | detail` of the finished job.
static OTA_RESULT: AtomicU64 = AtomicU64::new(0);

/// Starts `job`. The outcome comes at once where no scheduler runs, else through
/// [`take_ota_result`]. The caller has one job outstanding at most.
pub(super) fn submit_ota_job(job: OtaJob) -> Option<(OtaStatus, u32)> {
    if sched_arm64::thread_current() == 0 { return Some(job.run()); }
    if !TEARDOWN.is_open() { return Some((OtaStatus::UnsupportedKind, 0)); }
    *OTA_JOB.lock() = Some(job);
    wake_house();
    None
}

pub(super) fn take_ota_result() -> Option<(OtaStatus, u32)> {
    let result = OTA_RESULT.swap(0, Ordering::AcqRel);
    (result != 0).then(|| (OtaStatus::from_u16((result >> 32) as u16), result as u32))
}

fn publish_ota_result((status, detail): (OtaStatus, u32)) {
    OTA_RESULT.store(1 << 63 | u64::from(status as u16) << 32 | u64::from(detail), Ordering::Release);
    wake_eth();
}

impl OtaJob {
    fn run(self) -> (OtaStatus, u32) {
        use makepad_os_core::hal::HalError;
        let (what, result) = match self {
            Self::StageSlot { image, slot, tries } => ("slot stage", stage_slot(image, slot, tries)),
            Self::HoldRecovery => ("recovery hold", boot_store::with_store(|s| {
                if !s.device().is_persistent() { return Err(HalError::Unsupported); }
                s.put_kv(HOLD_RECOVERY_KEY, b"1")?;
                s.flush()
            }).map(|()| 0)),
        };
        match result {
            Ok(detail) => {
                jlog!("[net-ota] {what} stored");
                (OtaStatus::Ok, detail)
            }
            Err(e) => {
                jlog!("[net-ota] {what} refused: {e:?}");
                let status = match e {
                    HalError::NotFound | HalError::Unsupported | HalError::AlreadyMapped => OtaStatus::UnsupportedKind,
                    HalError::InvalidArg | HalError::Corrupt => OtaStatus::BadPayload,
                    HalError::NoSpace => OtaStatus::PayloadTooLarge,
                    _ => OtaStatus::InternalError,
                };
                (status, e as u32 + 1)
            }
        }
    }
}

/// One transaction holds the image and its trial, so a cut leaves the slot pair as it was.
/// Never the active slot, and never over a trial or a self-update that is still open.
fn stage_slot(mut image: KexecRx, slot: u8, tries: u8) -> Result<u32, makepad_os_core::hal::HalError> {
    use makepad_os_core::self_update::{installed_resident_key, SELF_UPDATE_KEY};
    if slot > 1 { return Err(HalError::InvalidArg); }
    makepad_os_core::kernel_verify::verify_arm64_kernel_image_for_page_size(image.bytes(), PAGE_SIZE_16K as u64)
        .map_err(|_| HalError::Corrupt)?;
    let pal = makepad_os_core::arm64::image_pal(image.bytes());
    let shared = boot_store::with_store(installed_resident_key)?;
    if let Some(needed) = resident_at(shared, &mut apple_hw::LogWriter).refuses_kernel(pal, makepad_os_core::abi::KERNEL_PAL_VERSION) {
        jlog!("[net-ota] the kernel provides PAL v{}, the stored resident needs v{needed}: store its resident first", pal.unwrap_or(0));
        return Err(HalError::Unsupported);
    }
    let letter = b'A' + slot;
    let tries = [b'0' + if tries == 0 { 3 } else { tries.min(5) }];
    boot_store::with_store(|s| {
        if !s.device().is_persistent() { return Err(HalError::Unsupported); }
        if s.stat_kv(AB_PENDING_KEY)?.is_some() || s.stat_kv(SELF_UPDATE_KEY)?.is_some() { return Err(HalError::AlreadyMapped); }
        let mut buf = [0; 16];
        let n = s.get_kv(AB_ACTIVE_KEY, &mut buf)?;
        let active = parse_slot_byte(&buf[..n]).ok_or(HalError::Corrupt)?;
        // The rollback target must exist.
        if active == letter || s.stat_kv(slot_image_key(active))?.is_none() { return Err(HalError::InvalidArg); }
        s.stage_put_kv(slot_image_key(letter), image.bytes())?;
        SlotResident::stage_unpair(s, slot)?;
        s.stage_put_kv(AB_PENDING_KEY, &[letter])?;
        s.stage_put_kv(AB_TRIES_KEY, &tries)?;
        s.stage_put_kv(AB_SEEN_KEY, &tries)?;
        s.commit()
    })?;
    Ok(u32::from(slot))
}

/// Present: the next boot holds recovery with USB-C and Ethernet up, and removes it.
const HOLD_RECOVERY_KEY: &[u8] = b"/boot/hold_recovery";
/// One digit: how many starts of the resident in a row ended before one proved stable.
const UNPROVEN_STARTS_KEY: &[u8] = b"/boot/unproven_starts";
/// What [`launch_from_mounted_store`] records for this boot; 0 leaves the record alone.
static START_COUNT: AtomicU8 = AtomicU8::new(0);

/// Whether this boot starts the resident, or stays in recovery because an operator asked or the
/// machine keeps resetting. A pending trial counts its own tries and rolls back by itself.
pub(super) fn resident_verdict(log: &mut dyn Write) -> BootVerdict {
    let trial = on_trial();
    let result = boot_store::with_store(|s| {
        if !s.device().is_persistent() { return Ok(BootVerdict::Launch { count: 0 }); }
        let hold = s.stat_kv(HOLD_RECOVERY_KEY)?.is_some();
        let mut digit = [0; 4];
        let stored = match s.stat_kv(UNPROVEN_STARTS_KEY)? {
            Some(_) if !trial => s.get_kv(UNPROVEN_STARTS_KEY, &mut digit).ok().map(|n| &digit[..n.min(4)]),
            _ => None,
        };
        let verdict = judge_boot(stored, hold, trial);
        // Recovery is held once: without the records cleared it would be held for good.
        if verdict == BootVerdict::Hold {
            if hold { s.stage_delete_kv(HOLD_RECOVERY_KEY)?; }
            if stored.is_some() { s.stage_delete_kv(UNPROVEN_STARTS_KEY)?; }
            s.commit()?;
        }
        Ok(verdict)
    });
    match result {
        Ok(BootVerdict::Launch { count }) => START_COUNT.store(count, Ordering::Release),
        Ok(BootVerdict::Hold) => {}
        Err(e) => {
            let _ = writeln!(log, "[boot] start record unusable: {e:?}");
            return BootVerdict::Launch { count: 0 };
        }
    }
    result.unwrap_or(BootVerdict::Hold)
}

/// 0 removes the record.
fn record_starts(count: u8) {
    let result = boot_store::with_store(|s| {
        if !s.device().is_persistent() { return Ok(()); }
        if count != 0 {
            s.put_kv(UNPROVEN_STARTS_KEY, &[b'0' + count])?;
        } else if s.stat_kv(UNPROVEN_STARTS_KEY)?.is_some() {
            s.delete_kv(UNPROVEN_STARTS_KEY)?;
        } else {
            return Ok(());
        }
        s.flush()
    });
    if let Err(e) = result { jlog!("[boot] cannot record this start: {e:?}"); }
}

enum SlotImage {
    /// This kernel, as the whole image in the slot has it.
    Running { slot: u8, sha256: [u8; 32] },
    Chainload(KexecRx),
}

impl SlotImage {
    /// The boot decision is made: this kernel is the slot's and says so, or hands over to it.
    fn settle(self) -> Option<KexecRx> {
        if let Self::Running { slot, sha256 } = &self {
            let trial = if on_trial() { BOOT_FLAG_TRIAL_BOOT } else { 0 };
            *RUNNING_DIGEST.lock() = Some(*sha256);
            *update::BOOTED.lock() = Some(UpdateHandoff { slot: slot - b'A', generation: 0 });
            pal_arm64::set_boot_identity(u32::from(slot - b'A'), BOOT_FLAG_AB_CONFIG | trial);
        }
        match self {
            Self::Running { .. } => None,
            Self::Chainload(rx) => Some(rx),
        }
    }
}

/// A missing or invalid slot cannot identify the running kernel.
fn load_slot(slot: u8, log: &mut dyn Write) -> Option<SlotImage> {
    let key = slot_image_key(slot);
    let len = boot_store::with_store(|s| s.open_kv_read(key).map(|c| c.len())).ok()?;
    if len < 64 || len > makepad_os_core::kernel_verify::KEXEC_MAX_BYTES {
        let _ = writeln!(log, "[boot-ab] slot {} Image size {} out of bounds", slot as char, len);
        return None;
    }
    let mut rx = KexecRx::new(len)?;
    if boot_store::with_store(|s| s.get_kv(key, rx.bytes())).is_err() {
        let _ = writeln!(log, "[boot-ab] failed reading slot {} Image", slot as char);
        return None;
    }
    if makepad_os_core::kernel_verify::verify_arm64_kernel_image_for_page_size(rx.bytes(), PAGE_SIZE_16K as u64).is_err() {
        let _ = writeln!(log, "[boot-ab] slot {} Image failed 16K ARM64 verification", slot as char);
        return None;
    }
    let (text_len, running_sha) = super::running_text_len_and_sha256();
    if rx.bytes().len() >= text_len && Sha256::digest(&rx.bytes()[..text_len]) == running_sha {
        let _ = writeln!(log, "[boot-ab] already running slot {} kernel", slot as char);
        return Some(SlotImage::Running { slot, sha256: Sha256::digest(rx.bytes()) });
    }
    Some(SlotImage::Chainload(rx))
}

/// Evaluates A/B kernel slot state in the mounted persistent store (`active_slot`, `pending_slot`,
/// `pending_tries`), performing automatic 3-strike rollback when `pending_tries == 0` and returning
/// a verified `KexecRx` when a different slot kernel should be chainloaded.
pub(super) fn check_ab_boot_slot(log: &mut dyn Write) -> Option<KexecRx> {
    let mut slot_buf = [0u8; 16];
    let pending = boot_store::with_store(|s| s.get_kv(AB_PENDING_KEY, &mut slot_buf))
        .ok()
        .and_then(|n| parse_slot_byte(&slot_buf[..n.min(slot_buf.len())]));
    if let Some(p) = pending {
        let image = load_slot(p, log);
        let running = matches!(image, Some(SlotImage::Running { .. }));
        let decision = boot_store::with_store(|s| {
            let decision = begin_trial(s, p, running)?;
            if decision == TrialDecision::Rollback {
                finish_trial(s, p, TrialOutcome::Rollback)?;
            }
            Ok(decision)
        });
        match decision {
            Ok(TrialDecision::Rollback) => {
                let fallback = other_slot(p);
                let _ = writeln!(log, "[boot-ab] trial exhausted, rolling back {} -> {}", p as char, fallback as char);
                return load_slot(fallback, log)?.settle();
            }
            Ok(TrialDecision::Attempt { remaining }) => {
                TRIAL_RECORDED.store(true, Ordering::Release);
                let _ = writeln!(log, "[boot-ab] trialing pending slot {} ({remaining} tries remaining)", p as char);
            }
            Err(e) => {
                let _ = writeln!(log, "[boot-ab] cannot record trial of slot {}: {e:?}", p as char);
                return None;
            }
        }
        // A refused handoff can continue booting this kernel. Only the
        // kernel which actually matches the candidate may promote it.
        if running {
            AB_PENDING_SLOT.store(p, Ordering::Release);
        }
        return image?.settle();
    }
    let active = boot_store::with_store(|s| s.get_kv(AB_ACTIVE_KEY, &mut slot_buf))
        .ok()
        .and_then(|n| parse_slot_byte(&slot_buf[..n.min(slot_buf.len())]))?;
    load_slot(active, log)?.settle()
}

/// Whether this kernel is itself the pending slot, still to be confirmed.
pub(in crate::arch::arm64) fn on_trial() -> bool { AB_PENDING_SLOT.load(Ordering::Acquire) != 0 }

/// Whether this boot spent one of the pending trial's tries. A restart otherwise finds the
/// trial as it is now.
pub(super) fn trial_recorded() -> bool { TRIAL_RECORDED.load(Ordering::Acquire) }

/// A pending system update can change the ABI of the resident shared by
/// both slots. Keep recovery available if a trial handoff could not run.
pub(super) fn trial_ready() -> bool {
    if on_trial() { return true; }
    boot_store::with_store(|s| Ok(s.stat_kv(AB_PENDING_KEY)?.is_none())).unwrap_or(false)
}

/// What the resident of this boot asks of this kernel, from its `MKPJID01` descriptor.
pub(super) fn stored_resident(log: &mut dyn Write) -> Resident {
    let _ = load_update_key(false);
    match update::boot_resident(update::UpdateCaller::Background) {
        Ok(resident) => resident_at(resident.key, log),
        Err(e) => {
            let _ = writeln!(log, "[apple-jit] this slot's resident is refused: {e:?}");
            match e {
                ResidentReject::Incompatible(e) => Resident::Needs(e.needed),
                // No PAL runs it: a trial that cannot start it spends its tries and rolls back.
                _ if on_trial() => Resident::Needs(0),
                _ => Resident::Missing,
            }
        }
    }
}

fn resident_at(key: &'static [u8], log: &mut dyn Write) -> Resident {
    let name = core::str::from_utf8(key).unwrap_or("?");
    let Ok(snap) = boot_store::with_store(|s| s.snapshot_kv(key)) else { return Resident::Missing };
    let mut read = |off: usize, out: &mut [u8]| {
        let len = out.len();
        boot_store::with_store(|s| s.read_snapshot(&snap, off as u64, out)).is_ok_and(|n| n == len)
    };
    let pal = match resident_pal(snap.byte_len as usize, &mut read) {
        Ok(pal) => pal,
        Err(e) => {
            let _ = writeln!(log, "[apple-jit] {name} PAL descriptor unreadable ({e}): its own entry check decides");
            return Resident::Unchecked;
        }
    };
    if pal.is_none() {
        let _ = writeln!(log, "[apple-jit] {name} carries no PAL descriptor: its own entry check decides");
    }
    Resident::of(pal, makepad_os_core::abi::KERNEL_PAL_VERSION)
}

/// Present from the restart that retries a refused slot handoff until a boot launches the
/// resident or runs the selected kernel, so one refusal restarts the machine at most once.
const HANDOFF_RETRY_KEY: &[u8] = b"/boot/handoff_retry";

/// An unreadable marker counts as present: a restart it cannot see could repeat forever.
pub(super) fn handoff_retried() -> bool {
    boot_store::with_store(|s| s.stat_kv(HANDOFF_RETRY_KEY)).map_or(true, |rec| rec.is_some())
}

pub(super) fn record_handoff_retry(retrying: bool) -> Result<(), makepad_os_core::hal::HalError> {
    boot_store::with_store(|s| {
        if !s.device().is_persistent() { return Err(makepad_os_core::hal::HalError::Unsupported); }
        if retrying {
            s.put_kv(HANDOFF_RETRY_KEY, b"1")?;
        } else if s.stat_kv(HANDOFF_RETRY_KEY)?.is_some() {
            s.delete_kv(HANDOFF_RETRY_KEY)?;
        } else {
            return Ok(());
        }
        s.flush()
    })
}

/// Mounts the uploaded RAM store, brings up GPU+HDMI handoff, switches into the full MakepadOS
/// ARM64 scheduler + 16 KiB PAL, and launches the stored resident. Never returns.
pub(super) fn launch_from_blob(
    blob: KexecRx,
    chip: u16,
    ram_bytes: u64,
    reserved: &[DtbMemRegion],
    display: DisplayBringup,
    bringup: Bringup,
    usb: Option<UsbConsole>,
    smc: Option<SmcTelemetry>,
) -> ! {
    let _ = apple_wdt::arm_recovery(30);
    let mut blob = blob;
    let image = match unpack_store_image(blob.bytes()) {
        Ok(image) => image,
        Err(e) => {
            jlog!("[apple-jit] RAM store unpack failed: {e}; rebooting to Stage-1");
            apple_wdt::reboot_now(1);
        }
    };
    let va = image.as_ptr() as u64;
    let blocks = (image.len() / STORE_BLOCK_SIZE) as u64;
    let backing = match image {
        Cow::Owned(bytes) => { drop(blob); Some(bytes) }
        Cow::Borrowed(_) => { blob.into_raw(); None }
    };
    if let Err(e) = boot_store::mount_ram_store(va, blocks, backing) {
        jlog!("[apple-jit] mount_ram_store failed: {e:?}; rebooting to Stage-1");
        apple_wdt::reboot_now(1);
    }
    launch_from_mounted_store(chip, ram_bytes, reserved, display, bringup, usb, smc)
}

/// Brings up GPU+HDMI handoff, 10-core SMP, resident `SCALER0+AVE`, full MakepadOS ARM64
/// scheduler + 16 KiB PAL, and launches the stored resident from the already-mounted store
/// (either a RAM store or a persistent ANS2 NVMe `MakepadOS-Store`). Never returns.
pub(super) fn launch_from_mounted_store(
    chip: u16,
    ram_bytes: u64,
    reserved: &[DtbMemRegion],
    mut display: DisplayBringup,
    mut bringup: Bringup,
    mut usb: Option<UsbConsole>,
    smc: Option<SmcTelemetry>,
) -> ! {
    let _ = apple_wdt::arm_recovery(30);
    let starts = START_COUNT.load(Ordering::Acquire);
    if starts != 0 { record_starts(starts); }
    // The resident scheduler owns the secondary CPUs and GPU. Warm kexec's boot-time
    // park/trampoline contract and the cold GPU RAM-store handoff no longer apply.
    if let Some(dev) = usb.as_mut() {
        dev.configure_smp_kexec(false, None);
        dev.set_ram_boot_available(false);
    }
    bringup.configure_net_kexec(false, None);
    bringup.start_bluetooth_from_store(reserved, &mut apple_hw::LogWriter);
    let _ = apple_wdt::arm_recovery(30);

    let handoff = match prepare_gpu_handoff(chip, reserved, &mut display, &mut usb) {
        Ok(h) => h,
        Err(e) => {
            jlog!("[apple-jit] GPU/HDMI handoff failed: {e}; rebooting to Stage-1");
            timer::delay_us(50_000);
            apple_wdt::reboot_now(1);
        }
    };
    let handoff_bytes = handoff.to_bytes();
    if let Err(e) = boot_store::with_store(|s| s.put_kv(APPLE_HANDOFF_KEY.as_bytes(), &handoff_bytes)) {
        jlog!("[apple-jit] failed to write {APPLE_HANDOFF_KEY}: {e:?}; rebooting to Stage-1");
        timer::delay_us(50_000);
        apple_wdt::reboot_now(1);
    }
    jlog!("[apple-jit] wrote {APPLE_HANDOFF_KEY} ({} bytes)", handoff_bytes.len());
    HANDOFF_CRC.store(handoff.crc(), Ordering::Release);
    publish_display_modes(&display);
    publish_gpu_irq();

    // Seed initial wall clock from `/etc/boot-time` if staged (SNTP refines it once DHCP binds).
    let mut boot_time_buf = [0u8; 32];
    if let Ok(n) = boot_store::with_store(|s| s.get_kv(BOOT_TIME_KEY, &mut boot_time_buf)) {
        if let Ok(text) = core::str::from_utf8(&boot_time_buf[..n.min(boot_time_buf.len())]) {
            if let Ok(secs) = text.trim().parse::<u64>() {
                pal_arm64::seed_wall_clock_secs(secs);
                jlog!("[apple-jit] seeded wall clock from /etc/boot-time ({secs})");
            }
        }
    }

    if let Some(dev) = usb.as_mut().filter(|_| media::boot_allows()) { dev.find_irq_lines(reserved); }
    with_console(|slot| *slot = usb);

    // Open the resident zero-copy `SCALER0 + AVE` encoder for DeskLink (uses TTBR1 only).
    #[cfg(any(feature = "board-apple", feature = "video-selftest"))]
    {
        let seam_pre = apple_hw::seam_faults();
        let serror_pre = apple_hw::serror_pending();
        let opened = match handoff.fbs_slice().first() {
            Some(f0) => {
                let nominal_kbps = if f0.width >= 3840 || f0.height >= 2160 { 35_000 } else { 12_000 };
                // AVE's rate control and key-frame interval count frames: encode at the monitor's rate.
                let fps = match display.hdmi_applied_mode().refresh_mhz { 0 => 60, mhz => mhz.div_ceil(1000) };
                let codec = if chip == 0x8132 { apple_ave::AveCodec::Hevc } else { apple_ave::AveCodec::H264 };
                super::apple_video::open_resident_pipeline(chip, reserved, codec, f0.width, f0.height, fps, nominal_kbps)
            }
            None => Err(String::from("no scanout buffer")),
        };
        let record = opened.map(|h| h.encode(HANDOFF_CRC.load(Ordering::Acquire)));
        publish_media_handoff(super::apple_video::APPLE_VIDEO_HANDOFF_KEY, &record, "SCALER0+AVE video encoder", seam_pre, serror_pre);
    }
    // Open resident Direct-AP `AVD v4` hardware H.264 decoder (SID 0 only, M3 held in reset).
    #[cfg(any(feature = "board-apple", feature = "avd-selftest"))]
    {
        let seam_pre = apple_hw::seam_faults();
        let serror_pre = apple_hw::serror_pending();
        let record = super::apple_avd_hw::open_resident_decoder(chip, reserved)
            .map(|h| h.encode(HANDOFF_CRC.load(Ordering::Acquire)));
        publish_media_handoff(super::apple_avd_hw::APPLE_AVD_HANDOFF_KEY, &record, "AVD v4 video decoder", seam_pre, serror_pre);
    }
    // SAFETY: single-threaded boot transition before spawning `apple_svc_entry`.
    unsafe { *SVC_BUNDLE.get() = Some(Box::new(SvcBundle { bringup, display, smc })); }

    // Stage iBoot Secure Enclave hardware entropy from ADT `/chosen/random-seed` before PAL init.
    let adt_seed_len = stage_adt_random_seed(reserved);

    // Switch lower-half TTBR0 from boot identity to empty 47-bit 16 KiB guest address space.
    apple_mmu::clear_boot_identity();
    apple_mmu::enable_ttbr0();

    // Install full kernel vectors + Apple FIQ handler, init PAL, then bring all M4 cores online.
    apple_aic::install_fiq_handler();
    vectors::install();
    sched_arm64::init_bsp();
    pal_arm64::init(ram_bytes, timer::counter());
    jlog!("[apple-jit] hw_trng: adt_random_seed={}B hw_csprng={}", adt_seed_len, pal_arm64::hw_csprng_ready());
    let (online_cores, p_cores, e_cores) = super::apple_smp::enter_scheduler();
    jlog!("[apple-jit] SMP scheduler online: {online_cores} Apple M4 core(s) ({p_cores} P-cores, {e_cores} E-cores)");
    super::super::apple_cpu_dvfs::log_live_status(&mut apple_hw::LogWriter);

    if sched_arm64::spawn_kernel_thread(apple_svc_entry, core::ptr::null_mut(), Some(0)).is_none() {
        jlog!("[apple-jit] cannot spawn apple-svc thread; rebooting to Stage-1");
        timer::delay_us(50_000);
        apple_wdt::reboot_now(1);
    }

    jlog!("[apple-jit] entering ARM64 scheduler (16 KiB PAL, 4 ms EL1 timer FIQ)");
    unsafe { core::arch::asm!("msr cntv_ctl_el0, xzr", "isb", options(nostack)) };
    let _ = apple_aic::take_fiq(true);
    timer::arm_tick_ms(4);
    Arm64::enable_irqs();
    sched_arm64::idle_loop()
}

static BOOT_SEED: RacyCell<[u8; 64]> = RacyCell::new([0; 64]);
static BOOT_SEED_LEN: AtomicUsize = AtomicUsize::new(0);

/// Stages healthy `/chosen/random-seed` bytes from the iBoot ADT before `pal_arm64::init`.
fn stage_adt_random_seed(reserved: &[DtbMemRegion]) -> usize {
    let Some(adt) = super::apple_gpu::find_adt(reserved) else { return 0; };
    let Some(seed) = adt.chosen_random_seed() else { return 0; };
    if !chosen_random_seed_healthy(seed) { return 0; }
    let len = seed.len().min(64);
    // SAFETY: called single-threaded on the boot CPU before SMP start or `pal_arm64::init`.
    unsafe { (&mut *BOOT_SEED.get())[..len].copy_from_slice(&seed[..len]); }
    BOOT_SEED_LEN.store(len, Ordering::Release);
    seed.len()
}

/// One-shot consumption of the staged iBoot Secure Enclave seed under `RNG`'s IRQ lock.
pub(in crate::arch::arm64) fn consume_boot_entropy(rng: &mut FastKeyErasureRng) {
    let len = BOOT_SEED_LEN.swap(0, Ordering::AcqRel);
    if len < 32 { return; }
    let mut local = [0u8; 64];
    // SAFETY: `BOOT_SEED_LEN.swap(0)` grants sole ownership of the staged boot bytes.
    unsafe {
        let buf = &mut *BOOT_SEED.get();
        local[..len].copy_from_slice(&buf[..len]);
        wipe_bytes(buf);
    }
    rng.mix_seed(b"apple:adt-random-seed", &local[..len], 256);
    wipe_bytes(&mut local);
}
