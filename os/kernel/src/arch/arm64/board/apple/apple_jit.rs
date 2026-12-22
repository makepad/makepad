//! Apple Silicon bare-metal -> resident `makepad-jit` handoff & kernel service runtime.
//!
//! Receives a RAM store image (raw `MKPSTORE` or `MKPLZ401`-compressed) over USB-C (`MAKEPAD1`),
//! mounts it via `boot_store::mount_ram_store`, brings up the HDMI swapchain and cold M4 GPU
//! carveouts, writes `/sys/apple-handoff` (`MKPAPL01`), switches `TTBR0` / `VBAR_EL1` / scheduler
//! to full MakepadOS resident mode, and launches `/sys/makepad-jit.elf`.

use super::apple_boot_policy::Resident;
use super::apple_bringup::Bringup;
use super::apple_display::{DisplayBringup, HdmiBufferLimits, HdmiModeResult, HdmiSwapchainBuffer, BOOT_SWAPCHAIN_BUFFERS};
use super::apple_gpu::{map_ram, Carveouts, SURFACE1_VA, SURFACE_VA};
use super::apple_hw::{self, Regs, SmcTelemetry};
use super::apple_pcie_hw::Ethernet;
use super::apple_trace::{self, Event};
use super::apple_usb_console::{KexecRx, UsbConsole};
use super::apple_wdt;
use super::super::{
    apple_aic, apple_mmu, jit_image_load, mm_heap, mmu::phys_to_virt, pal_arm64,
    boot_store, sched_arm64, timer, uart8250, update, vectors, Arm64, RacyCell,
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
use makepad_os_core::abi::{FramebufferInfo, PixelFormat, VirtioInputEvent};
use makepad_os_core::aead::wipe_bytes;
use makepad_os_core::csprng::FastKeyErasureRng;
use makepad_os_apple_core::apple_adt::chosen_random_seed_healthy;
use makepad_os_apple_core::apple_handoff::{
    AppleAppliedMode, AppleHandoff, AppleHandoffFb, APPLE_DISPLAY_MODES_KEY, APPLE_FB_FORMAT_BGRA8, APPLE_HANDOFF_KEY,
    APPLE_SET_MODE_ERR_BUSY, APPLE_SET_MODE_ERR_UNAVAILABLE, APPLE_SET_MODE_PENDING,
};
use makepad_os_apple_core::apple_silicon::PAGE_SIZE_16K;
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::Arch;
use makepad_os_core::{abi::ota::{lz4_frame, APPLE_STORE_UNPACKED_MAX}, lz4_boot};
use makepad_os_core::ota::{OtaStatus, Sha256};
use makepad_os_core::store::STORE_BLOCK_SIZE;
use makepad_os_core::store_update::{
    AB_ACTIVE_KEY, AB_PENDING_KEY, AB_TRIES_KEY, AB_SEEN_KEY, parse_slot_byte, other_slot,
    slot_image_key, begin_trial, TrialDecision, finish_trial, TrialOutcome,
};
use makepad_os_core::lockdep::rank;
use makepad_os_core::sync::IrqSpinLock;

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
const OTA_KEY_STORE_KEYS: &[&[u8]] = &[b"/etc/ota.key", b"/secrets/ota.key"];

/// Seconds between SMC samples taken for the serial log.
const THERMAL_SAMPLE_PERIOD_S: u64 = 4;

macro_rules! jlog {
    ($($arg:tt)*) => {{ let _ = writeln!(apple_hw::LogWriter, $($arg)*); }};
}

struct SvcBundle {
    bringup: Bringup,
    display: DisplayBringup,
    smc: Option<SmcTelemetry>,
    chip: u16,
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
#[path = "../../../../../../jit_host/src/hal_agx/input_queue.rs"]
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
static SVC_BUNDLE: RacyCell<Option<SvcBundle>> = RacyCell::new(None);
static REBOOT_REQUESTED: AtomicBool = AtomicBool::new(false);
static HEADLESS_SWAPCHAIN: AtomicBool = AtomicBool::new(false);
static HEADLESS_SLOT: AtomicU32 = AtomicU32::new(0);
static HEADLESS_FB_COUNT: AtomicU32 = AtomicU32::new(0);
static SVC_SLEEP_WORD: AtomicU32 = AtomicU32::new(0);
static INPUT_SEQ: AtomicU32 = AtomicU32::new(0);
static JIT_LAUNCH_DONE: AtomicBool = AtomicBool::new(false);
// Keep the presentation with its slot so a racing frame cannot re-arm a completed trial.
static AB_PENDING_SLOT: AtomicU8 = AtomicU8::new(0);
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
    SVC_SLEEP_WORD.fetch_add(1, Ordering::Release);
    sched_arm64::futex_wake(SVC_SLEEP_WORD.as_ptr(), u32::MAX);
}

/// Shared futex word that `apple_svc_entry` sleeps on between ticks.
pub(in crate::arch::arm64) fn svc_sleep_word() -> &'static AtomicU32 {
    &SVC_SLEEP_WORD
}

/// Wakes the core-0 `apple-svc` polling thread immediately.
pub(in crate::arch::arm64) fn wake_svc() {
    SVC_SLEEP_WORD.fetch_add(1, Ordering::Release);
    sched_arm64::futex_wake(SVC_SLEEP_WORD.as_ptr(), 1);
}

// Exclusive handoff only at startup, DART failure and shutdown. Packet processing
// never takes this lock and never borrows the service thread's PCIe controller.
static ETH_BUNDLE: IrqSpinLock<Option<Box<Ethernet>>, Arm64> = IrqSpinLock::new(None);
static ETH_SLEEP_WORD: AtomicU32 = AtomicU32::new(0);
const ETH_STOPPED: u32 = 0;
const ETH_RUNNING: u32 = 1;
const ETH_STOPPING: u32 = 2;
static ETH_STATE: AtomicU32 = AtomicU32::new(ETH_STOPPED);

pub(in crate::arch::arm64) fn wake_eth() {
    if ETH_STATE.load(Ordering::Acquire) == ETH_STOPPED {
        wake_svc();
        return;
    }
    // Only the first frame in a pending burst needs the scheduler lock.
    if ETH_SLEEP_WORD.swap(1, Ordering::Release) == 0 {
        sched_arm64::futex_wake(ETH_SLEEP_WORD.as_ptr(), 1);
    }
}

pub(super) fn start_eth(slot: &mut Option<Box<Ethernet>>) {
    let Some(net) = slot.take() else { return };
    *ETH_BUNDLE.lock() = Some(net);
    ETH_STATE.store(ETH_RUNNING, Ordering::Release);
    // Unpinned: every wake takes the least busy OS core (core 0, the service thread's, last),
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
    sched_arm64::thread_set_sched(makepad_os_core::abi::SCHED_CLASS_UI, makepad_os_core::abi::CORE_PREF_ANY);
    let mut net = ETH_BUNDLE.lock().take().expect("Ethernet worker owns the NICs");
    let mut last_sec = timer::monotonic_ns() / 1_000_000_000;
    loop {
        // Consume pending wakes before checking stop and draining TX. The futex
        // compares against zero again under the scheduler lock before sleeping.
        ETH_SLEEP_WORD.swap(0, Ordering::Acquire);
        if ETH_STATE.load(Ordering::Acquire) != ETH_RUNNING { break; }
        let sec = timer::monotonic_ns() / 1_000_000_000;
        let more = net.poll(sec != last_sec, &mut apple_hw::LogWriter);
        last_sec = sec;
        if net.needs_service() { break; }
        if !more {
            sched_arm64::futex_wait(ETH_SLEEP_WORD.as_ptr(), 0, 200_000);
        }
    }
    *ETH_BUNDLE.lock() = Some(net);
    ETH_STATE.store(ETH_STOPPED, Ordering::Release);
    sched_arm64::futex_wake(ETH_STATE.as_ptr(), 1);
    wake_svc();
}

fn stop_eth() {
    if ETH_STATE.compare_exchange(ETH_RUNNING, ETH_STOPPING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        wake_eth();
        while ETH_STATE.load(Ordering::Acquire) == ETH_STOPPING {
            sched_arm64::futex_wait(ETH_STATE.as_ptr(), ETH_STOPPING, -1);
        }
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
    apple_wdt::begin_frame();
    if HEADLESS_SWAPCHAIN.load(Ordering::Acquire) {
        let count = HEADLESS_FB_COUNT.load(Ordering::Acquire).max(2);
        return (HEADLESS_SLOT.fetch_add(1, Ordering::Relaxed) % count) as i32;
    }
    HDMI.acquire().map_or(-1, |slot| slot as i32)
}

fn note_trial_frame() -> bool {
    let slot = AB_PENDING_SLOT.load(Ordering::Acquire);
    matches!(slot, b'A' | b'B')
        && AB_PENDING_SLOT.compare_exchange(slot, slot | AB_PRESENTED, Ordering::AcqRel, Ordering::Relaxed).is_ok()
}

extern "C" fn hdmi_present_cb(slot: u32) -> i32 {
    if HEADLESS_SWAPCHAIN.load(Ordering::Acquire) {
        if note_trial_frame() { wake_svc(); }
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

extern "C" fn gpu_alloc_16k_cb(out_pa: *mut u64, out_va: *mut u64) -> i32 {
    if out_pa.is_null() || out_va.is_null() {
        return -1;
    }
    let Some(pa) = mm_heap::alloc_frames(apple_mmu::PAGE_16K_ORDER) else {
        return -1;
    };
    if pa.checked_add(UAT_PAGE_SIZE).is_none_or(|end| end > GPTBAT_PA_LIMIT) {
        mm_heap::free_frames(pa, apple_mmu::PAGE_16K_ORDER);
        return -1;
    }
    let va = phys_to_virt(pa);
    // SAFETY: newly allocated exclusive 16 KiB frame in the direct map.
    unsafe {
        core::ptr::write_bytes(va as *mut u8, 0, PAGE_SIZE_16K);
        apple_hw::dma_sync(va, PAGE_SIZE_16K);
        *out_pa = pa;
        *out_va = va;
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
                let key = b"/sys/makepad-jit.elf";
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

/// The board's Ethernet OTA key: `/etc/ota.key`, else `/secrets/ota.key`, as 64 hex digits.
fn stored_ota_key() -> Option<([u8; 32], &'static [u8])> {
    let mut buf = [0u8; 96];
    OTA_KEY_STORE_KEYS.iter().find_map(|&path| {
        let n = boot_store::with_store(|s| s.get_kv(path, &mut buf)).ok()?;
        let text = core::str::from_utf8(&buf[..n.min(buf.len())]).ok()?;
        makepad_os_core::arm64::parse_ota_key(text.trim()).map(|key| (key, path))
    })
}

/// Writes the one key of a USB-C `StorePut` into the mounted store. Only `/firmware/` keys
/// (the Broadcom images the BT driver loads at boot), a Bluetooth pairing database or
/// controller address the pairing codec accepts (keys exported from macOS, restored without
/// re-pairing; the driver loads them at the next boot) and a first `/etc/ota.key` of 64 hex
/// digits (the TCP OTA service reads it for its next session) are taken, so a running system's
/// pool, JIT, slot keys and an OTA key it already holds never change under it. The detail is the
/// value length, or the refusing HalError counted from 1.
pub(super) fn store_put(mut blob: KexecRx, log: &mut dyn Write) -> (OtaStatus, u32) {
    let Some((key, data)) = makepad_os_core::ota::split_store_put(blob.bytes()) else { return (OtaStatus::BadPayload, 0) };
    let refused = |log: &mut dyn Write, why: &str| {
        let _ = writeln!(log, "[usb] store put refused: {key}: {why}");
        (OtaStatus::BadPayload, 0)
    };
    match wireless::bt::pairing::check_restored_key(key.as_bytes(), data) {
        Some(Ok(())) => {}
        Some(Err(why)) => return refused(log, why),
        None if key.starts_with("/firmware/") => {}
        None if key.as_bytes() == OTA_KEY_STORE_KEYS[0] => {
            let Some(new) = core::str::from_utf8(data).ok().and_then(|t| makepad_os_core::arm64::parse_ota_key(t.trim())) else {
                return refused(log, "an OTA key is 64 hex digits");
            };
            if stored_ota_key().is_some_and(|(held, _)| held != new) {
                return refused(log, "the board already holds another OTA key");
            }
        }
        None => return refused(log, "not a /firmware/, Bluetooth or /etc/ota.key key"),
    }
    match boot_store::with_store(|s| { s.put_kv(key.as_bytes(), data)?; s.flush() }) {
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
    // The Ethernet OTA key and the resident's authenticated update authority are separate.
    if update::SELF_UPDATE_KEY_MATERIAL.lock().is_none() {
        let journal = match boot_store::with_store(|s| s.stat_kv(makepad_os_core::self_update::SELF_UPDATE_KEY)) {
            Ok(Some(_)) => "present, unverified",
            Ok(None) => "absent",
            Err(_) => "unreadable",
        };
        jlog!("[self-update] PAL status unavailable (EPERM, errno {}): no update authority, journal {journal}", update::SU_EPERM);
    }
    match jit_image_load::start_jit_host_from_store(b"/sys/makepad-jit.elf", jit_image_load::Splash::Boot) {
        Ok(tid) => {
            apple_wdt::ui_progress();
            jlog!("[apple-jit] makepad-jit launched (tid={tid})");
        }
        Err(e) => {
            jlog!("[apple-jit] FAILED to launch /sys/makepad-jit.elf: {e}");
        }
    }
    JIT_LAUNCH_DONE.store(true, Ordering::Release);
    wake_svc();
}

extern "C" fn apple_svc_entry(_arg: *mut u8) {
    super::apple_smp::BoardThread::Service.run(service);
}

extern "C" fn service(_arg: *mut u8) {
    // Keep USB-C console, Bluetooth/xHCI HID, the DCP, and the rolling hardware
    // watchdog ahead of CPU-bound Relax JIT workers on core 0.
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

    let joined = super::apple_smp::scheduler_ready();
    if !joined { super::apple_smp::report_secondary_faults(&mut apple_hw::LogWriter); }
    let retry = super::apple_smp::record_startup(joined, &mut apple_hw::LogWriter);
    if joined {
        // The first scheduled pass hands the NICs to apple-eth before any PAL traffic.
        bundle.bringup.poll_net(&mut apple_hw::LogWriter);
        jlog!("[apple-jit] starting /sys/makepad-jit.elf ...");
        if sched_arm64::spawn_kernel_thread(jit_loader_entry, core::ptr::null_mut(), None).is_none() {
            jlog!("[apple-jit] FAILED to spawn jit-loader thread");
        }
    } else if retry {
        jlog!("[smp] incomplete scheduler join. Retrying with a hardware restart");
        REBOOT_REQUESTED.store(true, Ordering::Release);
    } else {
        jlog!("[smp] incomplete scheduler join. Holding in USB recovery");
    }

    let launch_start_ns = timer::monotonic_ns();
    let mut stall_logged = !joined;
    let mut last_sec = launch_start_ns / 1_000_000_000;
    let mut thermal_log = apple_hw::ThermalLog::new();
    let mut trial_error = None;
    let mut usb_progress = false;
    let mut input_folded = (0, 0);
    let mut hid_batch = Vec::<VirtioInputEvent>::with_capacity(64);
    let _chip = bundle.chip;
    loop {
        let sleep_seq = SVC_SLEEP_WORD.load(Ordering::Acquire);
        apple_trace::sample(Event::Service, 1);
        let mut stage = apple_trace::TRACE.active().then(timer::monotonic_ns);
        super::super::apple_cpu_dvfs::service();
        uart8250::try_drain(256);
        if !stall_logged && !JIT_LAUNCH_DONE.load(Ordering::Acquire) {
            let waited_ms = timer::monotonic_ns().saturating_sub(launch_start_ns) / 1_000_000;
            if waited_ms >= 8_000 {
                stall_logged = true;
                let mut msg = alloc::string::String::with_capacity(256);
                sched_arm64::diag_summary(&mut msg);
                jlog!("[apple-jit] jit-loader stall after {waited_ms} ms: {msg}");
            }
        }
        let mut usb_reboot = false;
        let mut put = None;
        let flash = with_console(|slot| {
            if let Some(usb) = slot.as_mut() {
                let remaining = usb.upload_remaining();
                let result = usb.poll();
                usb_progress |= usb.upload_remaining() != remaining;
                if let Err(e) = result {
                    jlog!("[usb] console error in JIT mode: {e}");
                } else if let Some(blob) = usb.flash_store.take() {
                    return Some(blob);
                } else if let Some(blob) = usb.store_put.take() {
                    put = Some(blob);
                } else if usb.reboot {
                    usb.reboot = false;
                    usb_reboot = true;
                }
            }
            None
        });
        if let Some(blob) = flash {
            usb_reboot = flash_store(blob, &mut bundle.bringup, &mut apple_hw::LogWriter);
        }
        if let Some(blob) = put {
            let (status, detail) = store_put(blob, &mut apple_hw::LogWriter);
            with_console(|slot| if let Some(usb) = slot { usb.finish_put(status, detail) });
        }
        let net_reboot = bundle.bringup.take_net_reboot();
        if usb_reboot || net_reboot || REBOOT_REQUESTED.load(Ordering::Acquire) {
            let src = if net_reboot { "Ethernet OTA" } else if usb_reboot { "USB-C console" } else { "kernel" };
            jlog!("[apple-jit] reboot requested ({src}); flushing USB console and restarting to Stage-1");
            let flush_start = timer::monotonic_ns();
            while timer::monotonic_ns().saturating_sub(flush_start) < 20_000_000 {
                uart8250::try_drain(256);
                with_console(|slot| { if let Some(usb) = slot { let _ = usb.poll(); } });
                timer::delay_us(200);
            }
            let _ = apple_wdt::arm_recovery(5);
            // Recover exclusive ownership before parking CPUs and tearing down DMA.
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
            if let Some(mut smc) = bundle.smc.take() {
                let _ = smc.quiesce();
            }
            super::super::apple_cpu_dvfs::teardown_for_kexec(&mut apple_hw::LogWriter);
            apple_wdt::reboot_now(1);
        }

        apple_trace::stage(Event::Console, &mut stage);
        service_display(&mut bundle.display);
        apple_trace::stage(Event::Dcp, &mut stage);

        let sec = timer::monotonic_ns() / 1_000_000_000;
        let second_tick = sec != last_sec;
        if second_tick {
            last_sec = sec;
            if !joined {
                // In USB recovery there is no compositor to report progress.
                let _ = apple_wdt::arm_recovery(30);
            } else if usb_progress || JIT_LAUNCH_DONE.load(Ordering::Acquire) {
                usb_progress = false;
                apple_wdt::kick_jit();
            }
        }
        // Presentation, first frame and verification can arrive in any order.
        // Retry on the service tick, never on every frame or every wakeup.
        let pending = AB_PENDING_SLOT.load(Ordering::Acquire);
        if pending & AB_PRESENTED != 0 && (trial_error.is_none() || second_tick)
            && makepad_os_core::abi::boot_can_commit_stable(true, pal_arm64::app_first_frame_seen(),
                pal_arm64::app_verified(), pal_arm64::app_unhealthy())
        {
            let slot = pending & !AB_PRESENTED;
            // finish_trial rechecks both slots under the store lock. After an uncertain
            // superblock write the store refuses further mutations until remount.
            match boot_store::with_store(|s| {
                if !s.device().is_persistent() { return Err(makepad_os_core::hal::HalError::Unsupported); }
                finish_trial(s, slot, TrialOutcome::Confirm)
            }) {
                Ok(()) => {
                    AB_PENDING_SLOT.store(0, Ordering::Release);
                    jlog!("[boot-ab] committed slot {} after live WM frame", slot as char);
                }
                Err(e) if trial_error != Some(e) => {
                    trial_error = Some(e);
                    jlog!("[boot-ab] slot {} confirmation pending: {e:?}, retrying (uncertain writes require remount)", slot as char);
                }
                Err(_) => {}
            }
        }
        bundle.bringup.tick(second_tick, &mut apple_hw::LogWriter);
        if second_tick {
            let now = INPUT_QUEUE.lock().counters();
            if now != input_folded {
                input_folded = now;
                jlog!("[apple-jit] input consumer behind: {} records coalesced, {} autorepeats dropped since boot", now.0, now.1);
            }
        }
        if second_tick {
            // PMP's outbox must drain while the encoder is idle too.
            super::apple_video::service_resident_pmp();
            crate::drv::mailbox::check(timer::monotonic_ns());
        }
        // Temperatures and the fan cost SMC round trips: every THERMAL_SAMPLE_PERIOD_S for the
        // serial log, and every other second while telemetry is being read.
        let asked = super::super::pal_arm64::TELEMETRY_ASKED_NS.load(Ordering::Relaxed);
        let asked_now = asked != 0 && timer::monotonic_ns().saturating_sub(asked) < 5_000_000_000;
        if second_tick && (sec % THERMAL_SAMPLE_PERIOD_S == 0 || sec % 2 == 0 && asked_now) {
            if let Some(smc) = bundle.smc.as_mut() {
                match smc.refresh() {
                    Ok(()) => thermal_log.note(sec, &mut apple_hw::LogWriter),
                    Err(e) => {
                        jlog!("[smc] {e}");
                        if let Err(qe) = smc.quiesce() {
                            jlog!("[smc] quiesce after error failed: {qe}");
                        }
                        bundle.smc = None;
                        apple_hw::forget_smc_readings();
                    }
                }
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
        // DCP mailbox interrupts, presented frames, mode requests and reboot wake us earlier.
        sched_arm64::futex_wait(SVC_SLEEP_WORD.as_ptr(), sleep_seq, 1_000_000);
        apple_trace::stage(Event::Sleep, &mut stage);
    }
}

enum SlotImage {
    Running,
    Chainload(KexecRx),
}

impl SlotImage {
    fn into_chainload(self) -> Option<KexecRx> {
        match self {
            Self::Running => None,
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
        return Some(SlotImage::Running);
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
        let running = matches!(image, Some(SlotImage::Running));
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
                return load_slot(fallback, log)?.into_chainload();
            }
            Ok(TrialDecision::Attempt { remaining }) => {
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
        return image?.into_chainload();
    }
    let active = boot_store::with_store(|s| s.get_kv(AB_ACTIVE_KEY, &mut slot_buf))
        .ok()
        .and_then(|n| parse_slot_byte(&slot_buf[..n.min(slot_buf.len())]))?;
    load_slot(active, log)?.into_chainload()
}

/// A pending system update can change the ABI of the resident shared by
/// both slots. Keep recovery available if a trial handoff could not run.
pub(super) fn trial_ready() -> bool {
    if AB_PENDING_SLOT.load(Ordering::Acquire) != 0 { return true; }
    boot_store::with_store(|s| Ok(s.stat_kv(AB_PENDING_KEY)?.is_none())).unwrap_or(false)
}

/// What the stored resident asks of this kernel, from its `MKPJID01` descriptor.
pub(super) fn stored_resident(log: &mut dyn Write) -> Resident {
    let Ok(snap) = boot_store::with_store(|s| s.snapshot_kv(b"/sys/makepad-jit.elf")) else { return Resident::Missing };
    let mut read = |off: usize, out: &mut [u8]| {
        let len = out.len();
        boot_store::with_store(|s| s.read_snapshot(&snap, off as u64, out)).is_ok_and(|n| n == len)
    };
    let pal = match super::apple_boot_policy::resident_pal(snap.byte_len as usize, &mut read) {
        Ok(pal) => pal,
        Err(e) => {
            let _ = writeln!(log, "[apple-jit] /sys/makepad-jit.elf PAL descriptor unreadable ({e}): its own entry check decides");
            return Resident::Unchecked;
        }
    };
    if pal.is_none() {
        let _ = writeln!(log, "[apple-jit] /sys/makepad-jit.elf carries no PAL descriptor: its own entry check decides");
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
/// ARM64 scheduler + 16 KiB PAL, and launches `/sys/makepad-jit.elf`. Never returns.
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
/// scheduler + 16 KiB PAL, and launches `/sys/makepad-jit.elf` from the already-mounted store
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

    with_console(|slot| *slot = usb);

    // Load optional standalone OTA authentication key from `/etc/ota.key` (or `/secrets/ota.key`).
    if let Some((key, key_path)) = stored_ota_key() {
        bringup.set_net_ota_key(key);
        let path_str = core::str::from_utf8(key_path).unwrap_or("/etc/ota.key");
        jlog!("[apple-jit] loaded Ethernet OTA authentication key from {path_str}");
    }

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
                super::apple_video::open_resident_pipeline(chip, reserved, f0.width, f0.height, fps, nominal_kbps)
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
    unsafe { *SVC_BUNDLE.get() = Some(SvcBundle { bringup, display, smc, chip }); }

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
