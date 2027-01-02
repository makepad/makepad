//! Unified PCI HDA and USB Audio host for the resident MakepadOS image.
//!
//! Registers a single [`MakepadOsAudioHost`] on [`makepad_hal::audio_host`] at boot across all
//! MakepadOS architectures (x86_64 with PCI HDA + USB Audio; ARM64 Apple Silicon and RK3399 with
//! USB Audio). The control worker owns HDA codecs and USB stream lifecycles, and sleeps until a
//! request, an ended stream or a change of the USB devices wakes it (HDA jacks are polled);
//! each active HDA controller or USB Audio stream owns its realtime pump thread.
//!
//! A silent output is always listed after the hardware ones, so it is the default output exactly
//! while no healthy hardware output exists. Its stream runs the selected output callbacks at 1x on
//! the monotonic clock and discards what they render: app clocks that follow their audio output
//! (media playback, `AudioContext.currentTime`) advance without a speaker.
//!
//! An app callback that does not return holds its device's thread. The control worker waits for no
//! such thread, so the other devices go on, and the stall watch ([`Stalls`]) has the app ended after
//! a while, which frees the thread.
#![deny(unsafe_op_in_unsafe_fn)]

use makepad_hal::audio_host::{self, MakepadOsAudioHost};
use makepad_hal::media::{audio_dir, device_kind, AudioBlock, AudioDeviceInfo, AudioEntry, EntryChange, EntrySlot};
use makepad_os_core::abi::{
    KernelPalTable, UsbAudioDeviceInfo, UsbAudioStreamCfg, UsbXferReq, USB_AUDIO_DIR_CAPTURE,
    USB_AUDIO_DIR_PLAYBACK, USB_AUDIO_RATES, USB_DEV_TOPOLOGY, USB_TOPOLOGY_SETUP, USB_XFER_CONTROL,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const _: () = assert!(audio_dir::INPUT == device_kind::INPUT);
const _: () = assert!(audio_dir::OUTPUT == device_kind::OUTPUT);

/// High-16-bit prefix for USB Audio HAL device IDs; PCI HDA IDs occupy only bits 0..48.
pub const USB_AUDIO_ID_TAG: u64 = 0x5553_0000_0000_0000;
/// Fixed per-callback block size for USB Audio and silent output streams (~5.33 ms at 48 kHz).
pub const USB_PERIOD_FRAMES: usize = 256;
/// HAL device ID of the silent output, outside the USB Audio and PCI HDA ID spaces.
pub const SILENT_OUTPUT_ID: u64 = 0x4E55_4C4C_0000_0000;
const SILENT_OUTPUT_NAME: &str = "Silent output";
const SILENT_RATE: u32 = 48_000;
const SILENT_CHANNELS: u8 = 2;
/// How many blocks late a clock-paced block may start before its schedule restarts from now.
const CLOCK_MAX_LAG_BLOCKS: u64 = 8;

/// How often HDA cards are looked at, and the USB devices of a kernel that does not tell when
/// they change.
const CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(100);
const USB_IO_TIMEOUT_NS: i64 = 20_000_000;
/// How long the control worker waits for a device thread that is inside a callback. A healthy one
/// answers within a block; for a stalled one it comes back later.
const HANDOFF_WAIT: Duration = Duration::from_millis(200);
/// How long one callback may run until its app is given up (code it reaches for the first time may
/// have to be compiled first), and how long once the app's session is closed.
const STALLED: Duration = Duration::from_secs(30);
const STALLED_CLOSED: Duration = Duration::from_secs(2);
/// The time between two looks at the callbacks.
const STALL_LOOK: Duration = Duration::from_millis(500);

/// Rate negotiation order when opening a USB Audio stream.
const PREFERRED_RATES: [u32; 9] = [
    48_000, 44_100, 96_000, 88_200, 32_000, 16_000, 8_000, 192_000, 176_400,
];

// Negative kernel PAL errno values.
const EIO: i32 = -5;
const EAGAIN: i32 = -11;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;
const ETIMEDOUT: i32 = -110;

/// One callback of a session, as the thread of one device calls it. The next device it is bound to
/// has a client of its own on the same slot, so its calls do not hide one the last device is still in.
#[derive(Default)]
struct Client {
    slot: Arc<EntrySlot>,
    /// Counts each call's begin and end: odd while one runs.
    turns: AtomicU64,
}

impl Client {
    /// Calls `f` with the entry, unless there is none or it is being replaced.
    #[inline]
    #[cfg_attr(relax, makepad::no_alloc)]
    fn with(&self, f: impl FnOnce(&AudioEntry)) {
        self.slot.with(|entry| {
            self.turns.fetch_add(1, Ordering::Relaxed);
            f(entry);
            self.turns.fetch_add(1, Ordering::Relaxed);
        });
    }

    /// The call that runs now.
    fn running(&self) -> Option<u64> {
        Some(self.turns.load(Ordering::Relaxed)).filter(|turn| turn % 2 == 1)
    }
}

type Callbacks = Vec<Arc<Client>>;
type Routes = BTreeMap<(u32, u64), Callbacks>;

/// The sequence of the machine's USB devices, once it is not `seen` or after `timeout_ms` (0: at
/// once, `u32::MAX`: no limit). It moves when a device comes, goes or changes hands. `None` from
/// a kernel that does not count it.
pub fn wait_usb_topology(pal: &KernelPalTable, seen: u32, timeout_ms: u32) -> Option<u32> {
    let [op, request] = USB_TOPOLOGY_SETUP;
    let [a, b, c, d] = seen.to_le_bytes();
    let mut req = UsbXferReq { kind: USB_XFER_CONTROL, setup: [op, request, a, b, c, d, 0, 0], timeout_ms, ..Default::default() };
    ((pal.usb_device_xfer)(USB_DEV_TOPOLOGY, &mut req) == 0).then_some(req.actual)
}

/// Calls `changed` whenever the USB devices changed after this call, on a thread that sleeps in
/// the kernel in between. False when nobody will call it.
pub fn watch_usb_topology(pal: &'static KernelPalTable, name: &str, changed: impl Fn() + Send + 'static) -> bool {
    let Some(mut seen) = wait_usb_topology(pal, 0, 0) else { return false };
    let watcher = thread::Builder::new().name(name.into()).stack_size(64 << 10).spawn(move || {
        while let Some(now) = wait_usb_topology(pal, seen, u32::MAX) {
            if now != seen {
                seen = now;
                changed();
            }
        }
    });
    watcher.is_ok()
}

/// Collision-free 64-bit HAL device ID for a USB Audio direction (`audio_dir::INPUT` or `OUTPUT`).
pub const fn usb_audio_device_id(dev_id: u32, dir: u32) -> u64 {
    USB_AUDIO_ID_TAG | (((dir as u64) & 1) << 32) | (dev_id as u64)
}

fn usb_audio_name(info: &UsbAudioDeviceInfo) -> String {
    let end = info.name.iter().position(|&b| b == 0).unwrap_or(info.name.len());
    let text = std::str::from_utf8(&info.name[..end]).unwrap_or("").trim();
    if !text.is_empty() {
        text.to_string()
    } else {
        format!("USB Audio {:04x}:{:04x}", info.vendor, info.product)
    }
}

fn candidate_rates(rates_mask: u32) -> Vec<u32> {
    let mut out = Vec::with_capacity(PREFERRED_RATES.len());
    for rate in PREFERRED_RATES {
        if let Some(bit) = USB_AUDIO_RATES.iter().position(|&r| r == rate) {
            if rates_mask & (1u32 << bit) != 0 {
                out.push(rate);
            }
        }
    }
    if out.is_empty() {
        out.push(48_000);
        out.push(44_100);
    }
    out
}

fn pal_dir_for(dir: u32) -> u32 {
    if dir == audio_dir::INPUT {
        USB_AUDIO_DIR_CAPTURE
    } else {
        USB_AUDIO_DIR_PLAYBACK
    }
}

#[cfg_attr(relax, makepad::rt_audio)]
#[cfg_attr(relax, makepad::allow_effect(indirect_open, panic, reason = "the app callback is a registered fn pointer; the plane layout is the caller's"))]
fn call_entry_planes(
    entry: &AudioEntry,
    device: u64,
    sample_rate: f64,
    sample_time: f64,
    host_time: u64,
    frames: usize,
    channels: usize,
    scratch: &mut [f32],
    plane_ptrs: &mut [*mut f32],
) {
    debug_assert_eq!(scratch.len(), frames * channels);
    debug_assert_eq!(plane_ptrs.len(), channels);
    let base = scratch.as_mut_ptr();
    for ch in 0..plane_ptrs.len() {
        // SAFETY: `scratch` holds `channels` disjoint contiguous planes of `frames` floats.
        plane_ptrs[ch] = unsafe { base.add(ch * frames) };
    }
    let mut block = AudioBlock {
        device,
        sample_rate,
        sample_time,
        host_time,
        rate_scalar: 1.0,
        has_time: 1,
        frames: frames as u32,
        channels: channels as u32,
        planes: plane_ptrs.as_mut_ptr(),
    };
    // SAFETY: the caller holds its `EntrySlot`; `scratch` and `plane_ptrs` stay live for the
    // duration of this call with the exact `frames` x `channels` layout in `block`.
    unsafe { entry.call(&mut block) }
}

#[cfg_attr(relax, makepad::rt_audio)]
#[cfg_attr(relax, makepad::allow_effect(panic, reason = "indices stay inside frames x channels, which both buffers are sized for"))]
fn interleave_clamped(planar: &[f32], interleaved: &mut [f32], frames: usize, channels: usize) {
    for f in 0..frames {
        let dst = f * channels;
        for ch in 0..channels {
            let s = planar[ch * frames + f];
            interleaved[dst + ch] = if s.is_nan() { 0.0 } else { s.clamp(-1.0, 1.0) };
        }
    }
}

#[cfg_attr(relax, makepad::rt_audio)]
#[cfg_attr(relax, makepad::allow_effect(panic, reason = "indices stay inside frames x channels, which both buffers are sized for"))]
fn deinterleave(interleaved: &[f32], planar: &mut [f32], frames: usize, channels: usize) {
    for f in 0..frames {
        let src = f * channels;
        for ch in 0..channels {
            planar[ch * frames + f] = interleaved[src + ch];
        }
    }
}

/// Transport interface for kernel USB Audio operations (backed by `KernelPalTable` at runtime
/// and a deterministic mock in host unit tests).
pub trait UsbAudioBackend: Send + Sync + 'static {
    fn list_devices(&self) -> Vec<UsbAudioDeviceInfo>;
    fn open(&self, dev_id: u32, dir: u32, rate: u32, channels: u16) -> Result<u32, i32>;
    /// Moves 1 to `frames` frames, waiting for the first.
    fn io(&self, handle: u32, samples: &mut [f32], frames: usize, timeout_ns: i64) -> Result<usize, i32>;
    fn close(&self, handle: u32) -> Result<(), i32>;
    fn monotonic_ns(&self) -> u64;
}

struct PalUsbAudioBackend {
    pal: &'static KernelPalTable,
}

impl UsbAudioBackend for PalUsbAudioBackend {
    fn list_devices(&self) -> Vec<UsbAudioDeviceInfo> {
        let mut first = [UsbAudioDeviceInfo::default(); 8];
        let total = (self.pal.usb_audio_list)(first.as_mut_ptr(), first.len());
        if total <= first.len() {
            return first[..total].to_vec();
        }
        let mut devices = vec![UsbAudioDeviceInfo::default(); total];
        let total = (self.pal.usb_audio_list)(devices.as_mut_ptr(), devices.len());
        devices.truncate(total);
        devices
    }

    fn open(&self, dev_id: u32, dir: u32, rate: u32, channels: u16) -> Result<u32, i32> {
        let cfg = UsbAudioStreamCfg { dir, sample_rate: rate, channels, ..Default::default() };
        let handle = (self.pal.usb_audio_open)(dev_id, &cfg);
        if handle <= 0 {
            Err(if handle == 0 { EIO } else { handle })
        } else {
            Ok(handle as u32)
        }
    }

    fn io(&self, handle: u32, samples: &mut [f32], frames: usize, timeout_ns: i64) -> Result<usize, i32> {
        let moved = (self.pal.usb_audio_io)(handle, samples.as_mut_ptr(), frames, timeout_ns);
        if moved < 0 {
            Err(moved as i32)
        } else if moved == 0 || moved as usize > frames {
            // The kernel waits until frames moved, or says why none did.
            Err(EIO)
        } else {
            Ok(moved as usize)
        }
    }

    fn close(&self, handle: u32) -> Result<(), i32> {
        let rc = (self.pal.usb_audio_close)(handle);
        if rc == 0 || rc == ENODEV {
            Ok(())
        } else {
            Err(rc)
        }
    }

    fn monotonic_ns(&self) -> u64 {
        (self.pal.monotonic_ns)()
    }
}

// --- Lock-free / off-RT callback handoff for active stream threads -----------------------------

#[derive(Default)]
struct CallbackSwap {
    pending: AtomicBool,
    /// The next callbacks while `pending`, then the ones they replaced.
    slot: Mutex<Callbacks>,
}

struct StreamShared {
    stop: AtomicBool,
    exited: AtomicBool,
    disconnected: AtomicBool,
    failed: AtomicBool,
    swap: CallbackSwap,
    left: Condvar,
}

impl StreamShared {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            disconnected: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            swap: CallbackSwap::default(),
            left: Condvar::new(),
        }
    }

    /// Non-blocking callback snapshot swap on the realtime thread; old callbacks stay in the
    /// slot for control to drop.
    #[inline]
    #[cfg_attr(relax, makepad::no_alloc)]
    fn poll_swap(&self, callbacks: &mut Callbacks) {
        if !self.swap.pending.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.swap.slot.try_lock() {
            std::mem::swap(callbacks, &mut guard);
            self.swap.pending.store(false, Ordering::Release);
        }
    }
}

/// What paces a stream's blocks.
#[derive(Clone, Copy)]
enum Pacing {
    /// The open USB Audio stream with this handle: its I/O waits for the device.
    Usb(u32),
    /// The monotonic clock, for the silent output: one block each `frames / sample_rate` seconds.
    Clock,
}

impl Pacing {
    fn close(self, backend: &dyn UsbAudioBackend) {
        if let Pacing::Usb(handle) = self {
            let _ = backend.close(handle);
        }
    }
}

/// The block schedule of a clock-paced stream: the block starting at frame `n` is due
/// `n / rate` seconds after the epoch, so the rate is exact over any run length.
struct BlockClock {
    epoch_ns: u64,
    epoch_frames: u64,
    rate: u64,
    max_lag_ns: u64,
}

impl BlockClock {
    fn new(now_ns: u64, sample_rate: u32, frames: usize) -> Self {
        let rate = u64::from(sample_rate.max(1));
        let max_lag_ns = CLOCK_MAX_LAG_BLOCKS * frames as u64 * 1_000_000_000 / rate;
        Self { epoch_ns: now_ns, epoch_frames: 0, rate, max_lag_ns }
    }

    /// When the block starting at frame `frames` is due on the monotonic clock. A block that is
    /// already more than [`CLOCK_MAX_LAG_BLOCKS`] late at `now_ns` (a stalled thread) restarts the
    /// schedule at `now_ns`: the stall is skipped, as a device underrun skips it, not rendered in
    /// a burst. Smaller lateness is caught up by rendering the late blocks at once.
    #[cfg_attr(relax, makepad::no_alloc)]
    fn due(&mut self, frames: u64, now_ns: u64) -> u64 {
        let elapsed = u128::from(frames.wrapping_sub(self.epoch_frames)) * 1_000_000_000 / u128::from(self.rate);
        let due = self.epoch_ns.saturating_add(u64::try_from(elapsed).unwrap_or(u64::MAX));
        if now_ns.saturating_sub(due) > self.max_lag_ns {
            self.epoch_ns = now_ns;
            self.epoch_frames = frames;
            return now_ns;
        }
        due
    }
}

struct StreamWorker {
    pacing: Pacing,
    shared: Arc<StreamShared>,
    thread: JoinHandle<Callbacks>,
}

impl StreamWorker {
    fn start(
        backend: Arc<dyn UsbAudioBackend>,
        host: Arc<Host>,
        device: u64,
        dir: u32,
        pacing: Pacing,
        sample_rate: u32,
        channels: usize,
        callbacks: Callbacks,
        io_timeout_ns: i64,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(StreamShared::new());
        let rt_shared = shared.clone();
        let name = match pacing {
            Pacing::Clock => "silent-audio-out",
            Pacing::Usb(_) if dir == audio_dir::OUTPUT => "usb-audio-out",
            Pacing::Usb(_) => "usb-audio-in",
        };
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            let mut callbacks = callbacks;
            // Pre-allocate all realtime working buffers once before entering the audio loop.
            let frames = USB_PERIOD_FRAMES;
            let sample_count = frames * channels;
            let mut interleaved = vec![0.0f32; sample_count];
            let mut scratch = vec![0.0f32; sample_count];
            let mut mix = vec![0.0f32; if dir == audio_dir::OUTPUT { sample_count } else { 0 }];
            let mut plane_ptrs = vec![std::ptr::null_mut::<f32>(); channels];
            let mut frames_processed = 0u64;
            let rate_f64 = f64::from(sample_rate);

            if dir == audio_dir::OUTPUT {
                let mut clock = BlockClock::new(backend.monotonic_ns(), sample_rate, frames);
                'playback: while !rt_shared.stop.load(Ordering::Acquire) {
                    rt_shared.poll_swap(&mut callbacks);
                    let sample_time = frames_processed as f64;
                    let host_time = match pacing {
                        Pacing::Usb(_) => backend.monotonic_ns(),
                        // Parked until the block is due; a stop or a callback swap unparks it.
                        Pacing::Clock => {
                            let now = backend.monotonic_ns();
                            let due = clock.due(frames_processed, now);
                            if now < due {
                                thread::park_timeout(Duration::from_nanos(due - now));
                                continue;
                            }
                            due
                        }
                    };
                    mix.fill(0.0);
                    for slot in &callbacks {
                        scratch.fill(0.0);
                        slot.with(|e| {
                            call_entry_planes(
                                e,
                                device,
                                rate_f64,
                                sample_time,
                                host_time,
                                frames,
                                channels,
                                &mut scratch,
                                &mut plane_ptrs,
                            );
                        });
                        for (dst, &src) in mix.iter_mut().zip(&scratch) {
                            *dst += src;
                        }
                    }
                    frames_processed = frames_processed.wrapping_add(frames as u64);
                    // The silent output's block ends here: nothing plays it.
                    let Pacing::Usb(handle) = pacing else { continue };
                    interleave_clamped(&mix, &mut interleaved, frames, channels);

                    let mut offset = 0usize;
                    while offset < frames && !rt_shared.stop.load(Ordering::Acquire) {
                        rt_shared.poll_swap(&mut callbacks);
                        let want = frames - offset;
                        match backend.io(handle, &mut interleaved[offset * channels..], want, io_timeout_ns) {
                            Ok(n) => offset += n,
                            Err(ETIMEDOUT) | Err(EAGAIN) => {}
                            Err(ENODEV) => {
                                rt_shared.disconnected.store(true, Ordering::Release);
                                break 'playback;
                            }
                            Err(e) => {
                                eprintln!("[usb-audio] output {device:#x} io error: {e}");
                                rt_shared.failed.store(true, Ordering::Release);
                                break 'playback;
                            }
                        }
                    }
                }
            } else if let Pacing::Usb(handle) = pacing {
                let mut filled = 0usize;
                'capture: while !rt_shared.stop.load(Ordering::Acquire) {
                    rt_shared.poll_swap(&mut callbacks);
                    let want = frames - filled;
                    match backend.io(handle, &mut interleaved[filled * channels..], want, io_timeout_ns) {
                        Ok(n) => filled += n,
                        Err(ETIMEDOUT) | Err(EAGAIN) => continue,
                        Err(ENODEV) => {
                            rt_shared.disconnected.store(true, Ordering::Release);
                            break 'capture;
                        }
                        Err(e) => {
                            eprintln!("[usb-audio] input {device:#x} io error: {e}");
                            rt_shared.failed.store(true, Ordering::Release);
                            break 'capture;
                        }
                    }
                    if filled < frames {
                        continue;
                    }
                    rt_shared.poll_swap(&mut callbacks);
                    let sample_time = frames_processed as f64;
                    let host_time = backend.monotonic_ns();
                    frames_processed = frames_processed.wrapping_add(frames as u64);
                    for slot in &callbacks {
                        slot.with(|e| {
                            deinterleave(&interleaved, &mut scratch, frames, channels);
                            call_entry_planes(
                                e,
                                device,
                                rate_f64,
                                sample_time,
                                host_time,
                                frames,
                                channels,
                                &mut scratch,
                                &mut plane_ptrs,
                            );
                        });
                    }
                    filled = 0;
                }
            }

            // The callbacks go back with the thread's result: control drops them after `join()`.
            {
                let _slot = rt_shared.swap.slot.lock().unwrap();
                rt_shared.exited.store(true, Ordering::Release);
                rt_shared.left.notify_all();
            }
            host.notify_control();
            callbacks
        })?;
        Ok(Self { pacing, shared, thread })
    }

    fn has_exited(&self) -> bool {
        self.shared.exited.load(Ordering::Acquire)
    }

    /// Hands the thread its next callbacks, which it takes up before its next block. An entry that
    /// goes away is retired by its own slot, so nothing waits for that here.
    fn exchange_callbacks(&self, next: Callbacks) {
        let old = {
            let mut slot = self.shared.swap.slot.lock().unwrap();
            self.shared.swap.pending.store(true, Ordering::Release);
            std::mem::replace(&mut *slot, next)
        };
        self.thread.thread().unpark();
        drop(old);
    }

    /// Asks the thread to leave. Whether it did within [`HANDOFF_WAIT`].
    fn stop(&self) -> bool {
        self.shared.stop.store(true, Ordering::Release);
        self.thread.thread().unpark();
        let slot = self.shared.swap.slot.lock().unwrap();
        drop(self.shared.left.wait_timeout_while(slot, HANDOFF_WAIT, |_| !self.has_exited()).unwrap());
        self.has_exited()
    }

    /// Closes the stream of a thread that has exited.
    fn close(self, backend: &dyn UsbAudioBackend) {
        drop(self.thread.join());
        self.pacing.close(backend);
    }
}

struct DeviceRoute {
    id: u64,
    dev_id: u32,
    dir: u32,
    channels: u8,
    rates_mask: u32,
    name: String,
    callbacks: Callbacks,
    stream: Option<StreamWorker>,
    failed: bool,
}

struct UsbAudioManager {
    backend: Arc<dyn UsbAudioBackend>,
    routes: Vec<DeviceRoute>,
    /// The silent output ([`SILENT_OUTPUT_ID`]), listed after every hardware device; no USB
    /// device is behind it, so `dev_id` and `rates_mask` are unused and it never goes away.
    silent: DeviceRoute,
    /// The stopped streams, by device, whose thread is still inside a callback.
    leaving: Vec<(u64, StreamWorker)>,
    io_timeout_ns: i64,
}

impl UsbAudioManager {
    fn new(backend: Arc<dyn UsbAudioBackend>, io_timeout_ns: i64) -> Self {
        let silent = DeviceRoute {
            id: SILENT_OUTPUT_ID,
            dev_id: 0,
            dir: audio_dir::OUTPUT,
            channels: SILENT_CHANNELS,
            rates_mask: 0,
            name: SILENT_OUTPUT_NAME.into(),
            callbacks: Vec::new(),
            stream: None,
            failed: false,
        };
        Self { backend, routes: Vec::new(), silent, leaving: Vec::new(), io_timeout_ns }
    }

    /// Stops the stream of `device` and closes it, now or once its thread has left a callback.
    fn stop_stream(backend: &dyn UsbAudioBackend, leaving: &mut Vec<(u64, StreamWorker)>, device: u64, stream: StreamWorker) {
        if stream.stop() {
            stream.close(backend);
        } else {
            eprintln!("[audio] {device:#x}: its thread is inside a callback; the stream closes later");
            leaving.push((device, stream));
        }
    }

    /// Synchronizes USB Audio endpoints against the kernel device list and reaps any exited
    /// stream workers. Returns `true` if the published device list may have changed.
    fn refresh(&mut self) -> bool {
        for i in (0..self.leaving.len()).rev() {
            if self.leaving[i].1.has_exited() {
                self.leaving.swap_remove(i).1.close(&*self.backend);
            }
        }

        let mut changed = false;
        let mut desired: Vec<(u32, u32, u8, u32, String)> = Vec::new();
        for info in self.backend.list_devices() {
            let name = usb_audio_name(&info);
            if info.dirs & USB_AUDIO_DIR_PLAYBACK != 0 && info.playback_channels > 0 {
                desired.push((
                    info.dev_id,
                    audio_dir::OUTPUT,
                    info.playback_channels,
                    info.rates,
                    name.clone(),
                ));
            }
            if info.dirs & USB_AUDIO_DIR_CAPTURE != 0 && info.capture_channels > 0 {
                desired.push((
                    info.dev_id,
                    audio_dir::INPUT,
                    info.capture_channels,
                    info.rates,
                    name,
                ));
            }
        }
        desired.sort_by_key(|&(dev_id, dir, _, _, _)| (dev_id, dir));

        // Tear down routes whose USB device disappeared.
        let mut i = 0;
        while i < self.routes.len() {
            let key = (self.routes[i].dev_id, self.routes[i].dir);
            if desired.iter().any(|&(d, dir, _, _, _)| (d, dir) == key) {
                i += 1;
            } else {
                let mut gone = self.routes.remove(i);
                if let Some(stream) = gone.stream.take() {
                    Self::stop_stream(&*self.backend, &mut self.leaving, gone.id, stream);
                }
                changed = true;
            }
        }

        // Reap streams that exited asynchronously (e.g. ENODEV race or I/O error).
        for route in &mut self.routes {
            if route.stream.as_ref().is_some_and(StreamWorker::has_exited) {
                let stream = route.stream.take().unwrap();
                let failed = stream.shared.failed.load(Ordering::Acquire)
                    || stream.shared.disconnected.load(Ordering::Acquire);
                stream.close(&*self.backend);
                route.callbacks.clear();
                if failed && !route.failed {
                    route.failed = true;
                    changed = true;
                }
            }
        }

        // Update existing routes and insert newly attached ones.
        for (dev_id, dir, channels, rates_mask, name) in desired {
            if let Some(route) = self.routes.iter_mut().find(|r| r.dev_id == dev_id && r.dir == dir) {
                if route.channels != channels || route.rates_mask != rates_mask || route.name != name {
                    route.channels = channels;
                    route.rates_mask = rates_mask;
                    route.name = name;
                    changed = true;
                }
            } else {
                self.routes.push(DeviceRoute {
                    id: usb_audio_device_id(dev_id, dir),
                    dev_id,
                    dir,
                    channels,
                    rates_mask,
                    name,
                    callbacks: Vec::new(),
                    stream: None,
                    failed: false,
                });
                changed = true;
            }
        }
        self.routes.sort_by_key(|r| (r.dev_id, r.dir));
        changed
    }

    fn open_stream(backend: &dyn UsbAudioBackend, route: &DeviceRoute) -> Result<(Pacing, u32), i32> {
        if route.id == SILENT_OUTPUT_ID {
            return Ok((Pacing::Clock, SILENT_RATE));
        }
        let pal_dir = pal_dir_for(route.dir);
        let channels = u16::from(route.channels);
        let mut last_err = EINVAL;
        for rate in candidate_rates(route.rates_mask) {
            match backend.open(route.dev_id, pal_dir, rate, channels) {
                Ok(handle) => return Ok((Pacing::Usb(handle), rate)),
                Err(EINVAL) => last_err = EINVAL,
                Err(err) => return Err(err),
            }
        }
        Err(last_err)
    }

    fn reconcile(&mut self, wanted: &Routes, host: &Arc<Host>) -> bool {
        let mut changed = false;
        // Close deselected streams before opening newly selected ones.
        for opening in [false, true] {
            for route in self.routes.iter_mut().chain([&mut self.silent]) {
                let next = wanted.get(&(route.dir, route.id)).map(Vec::as_slice).unwrap_or_default();
                if opening == next.is_empty() {
                    continue;
                }
                if next.is_empty() {
                    if let Some(stream) = route.stream.take() {
                        Self::stop_stream(&*self.backend, &mut self.leaving, route.id, stream);
                    }
                    route.callbacks.clear();
                    if route.failed {
                        route.failed = false;
                        changed = true;
                    }
                    continue;
                }
                if route.failed {
                    continue;
                }
                if let Some(stream) = route.stream.as_ref() {
                    let same = next.len() == route.callbacks.len()
                        && next.iter().zip(&route.callbacks).all(|(a, b)| Arc::ptr_eq(a, b));
                    if !same {
                        stream.exchange_callbacks(next.to_vec());
                        route.callbacks = next.to_vec();
                    }
                    continue;
                }
                // Its last stream still holds the device; that thread wakes control when it leaves.
                if self.leaving.iter().any(|&(device, _)| device == route.id) {
                    continue;
                }
                match Self::open_stream(&*self.backend, route) {
                    Ok((pacing, rate)) => {
                        match StreamWorker::start(
                            self.backend.clone(),
                            host.clone(),
                            route.id,
                            route.dir,
                            pacing,
                            rate,
                            usize::from(route.channels),
                            next.to_vec(),
                            self.io_timeout_ns,
                        ) {
                            Ok(worker) => {
                                route.stream = Some(worker);
                                route.callbacks = next.to_vec();
                            }
                            Err(err) => {
                                pacing.close(&*self.backend);
                                eprintln!("[usb-audio] spawn worker {:#x}: {err}", route.id);
                                route.failed = true;
                                changed = true;
                            }
                        }
                    }
                    Err(err) => {
                        if err != ENODEV {
                            eprintln!("[usb-audio] open {:#x} (dev={}): {err}", route.id, route.dev_id);
                        }
                        route.failed = true;
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    #[cfg(test)]
    fn shutdown(&mut self) {
        for route in self.routes.iter_mut().chain([&mut self.silent]) {
            if let Some(stream) = route.stream.take() {
                Self::stop_stream(&*self.backend, &mut self.leaving, route.id, stream);
            }
            route.callbacks.clear();
        }
    }
}

// --- Unified MakepadOsAudioHost -----------------------------------------------------------------

#[derive(Default)]
struct Selection {
    // HAL slot indices refer to the order in AudioUse for a session and direction.
    devices: Vec<u64>,
    entries: BTreeMap<u32, Arc<Client>>,
}

#[derive(Default)]
struct Requests {
    by_session: BTreeMap<(u32, u32), Selection>,
    /// The clients taken off a device since the stall watch last looked.
    unbound: Vec<(u32, Arc<Client>)>,
    /// The sessions closed since then.
    closed: Vec<u32>,
    changed: bool,
}

impl Requests {
    fn routes(&self) -> Routes {
        let mut routes = Routes::new();
        for (&(_, dir), selection) in &self.by_session {
            for (index, &device) in selection.devices.iter().enumerate() {
                routes.entry((dir, device)).or_default().push(selection.entries[&(index as u32)].clone());
            }
        }
        routes
    }
}

/// A client the stall watch follows, and since when the call it is in has run.
struct Watched {
    session: u32,
    client: Arc<Client>,
    /// No device calls it any more: it goes once its last call is over.
    unbound: bool,
    closed: bool,
    call: Option<(u64, Instant)>,
    told: bool,
}

/// The stall watch: which sessions hold a device thread in a callback that does not return.
#[derive(Default)]
struct Stalls(Vec<Watched>);

impl Stalls {
    /// One look, at `now`. Answers the sessions whose callback has run too long, once per call.
    fn look(&mut self, requests: &mut Requests, now: Instant) -> Vec<(u32, Duration)> {
        for (session, client) in requests.unbound.drain(..) {
            match self.0.iter_mut().find(|w| Arc::ptr_eq(&w.client, &client)) {
                Some(watched) => watched.unbound = true,
                None => self.0.push(Watched { session, client, unbound: true, closed: false, call: None, told: false }),
            }
        }
        for session in requests.closed.drain(..) {
            self.0.iter_mut().filter(|w| w.session == session).for_each(|w| w.closed = true);
        }
        for (&(session, _), selection) in &requests.by_session {
            for client in selection.entries.values() {
                if !self.0.iter().any(|w| Arc::ptr_eq(&w.client, client)) {
                    self.0.push(Watched { session, client: client.clone(), unbound: false, closed: false, call: None, told: false });
                }
            }
        }
        let mut stalled = Vec::new();
        self.0.retain_mut(|w| {
            let Some(turn) = w.client.running() else {
                (w.call, w.told) = (None, false);
                return !w.unbound;
            };
            let since = match w.call {
                Some((seen, since)) if seen == turn => since,
                _ => {
                    (w.call, w.told) = (Some((turn, now)), false);
                    now
                }
            };
            let ran = now.duration_since(since);
            if !w.told && ran >= if w.closed { STALLED_CLOSED } else { STALLED } {
                w.told = true;
                stalled.push((w.session, ran));
            }
            true
        });
        stalled
    }
}

struct Host {
    devices: Mutex<Arc<Vec<AudioDeviceInfo>>>,
    /// tells the HAL that the list changed
    tell: Box<dyn Fn() + Send + Sync>,
    requests: Mutex<Requests>,
    wake_control: Condvar,
    /// A session came for the stall watch, which sleeps while there is none.
    wake_watch: Condvar,
}

impl Host {
    fn new(tell: impl Fn() + Send + Sync + 'static) -> Self {
        Self { devices: Default::default(), tell: Box::new(tell), requests: Default::default(), wake_control: Condvar::new(), wake_watch: Condvar::new() }
    }

    fn notify_control(&self) {
        self.requests.lock().unwrap().changed = true;
        self.wake_control.notify_one();
    }

    /// The stall watch's thread: `stalled` hears of a session whose callback does not return.
    fn watch_stalls(&self, stalled: impl Fn(u32, Duration)) {
        let mut stalls = Stalls::default();
        loop {
            let mut requests = self.requests.lock().unwrap();
            if stalls.0.is_empty() {
                requests = self.wake_watch.wait_while(requests, |r| r.by_session.is_empty() && r.unbound.is_empty() && r.closed.is_empty()).unwrap();
            }
            let found = stalls.look(&mut requests, Instant::now());
            drop(requests);
            for (session, ran) in found {
                stalled(session, ran);
            }
            thread::sleep(STALL_LOOK);
        }
    }

    fn publish(
        &self,
        #[cfg(feature = "pci-hda")] cards: &[hda::Card],
        usb: &UsbAudioManager,
    ) {
        let mut devices = Vec::new();
        let mut default = [true; 2];

        #[cfg(feature = "pci-hda")]
        for card in cards {
            card.push_devices(&mut devices, &mut default);
        }

        for route in usb.routes.iter().chain([&usb.silent]) {
            let kind = route.dir;
            let is_default = !route.failed && std::mem::take(&mut default[kind as usize]);
            devices.push(AudioDeviceInfo {
                id: route.id,
                kind,
                is_default,
                has_failed: route.failed,
                channels: u32::from(route.channels),
                name: route.name.clone(),
            });
        }

        let old = self.devices.lock().unwrap().clone();
        if *old != devices {
            *self.devices.lock().unwrap() = Arc::new(devices);
            (self.tell)();
        }
    }
}

impl MakepadOsAudioHost for Host {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        let snapshot = self.devices.lock().unwrap().clone();
        (*snapshot).clone()
    }

    fn use_devices(&self, session: u32, dir: u32, _: u32, devices: &[u64]) {
        let mut requests = self.requests.lock().unwrap();
        let requests = &mut *requests;
        let selection = requests.by_session.entry((session, dir)).or_default();
        if selection.devices != devices {
            let last = std::mem::replace(&mut selection.devices, devices.to_vec());
            for (index, _) in last.iter().enumerate().filter(|&(index, device)| devices.get(index) != Some(device)) {
                let client = selection.entries.entry(index as u32).or_default();
                let next = Arc::new(Client { slot: client.slot.clone(), ..Default::default() });
                requests.unbound.push((session, std::mem::replace(client, next)));
            }
            for index in 0..devices.len() {
                selection.entries.entry(index as u32).or_default();
            }
            requests.changed = true;
            self.wake_control.notify_one();
            self.wake_watch.notify_one();
        }
    }

    fn set_entry(&self, session: u32, dir: u32, index: u32, entry: Option<AudioEntry>) -> EntryChange {
        let client = self
            .requests
            .lock()
            .unwrap()
            .by_session
            .entry((session, dir))
            .or_default()
            .entries
            .entry(index)
            .or_default()
            .clone();
        self.wake_watch.notify_one();
        client.slot.begin_replace(entry)
    }

    fn session_closed(&self, session: u32) -> Vec<EntryChange> {
        let mut requests = self.requests.lock().unwrap();
        let removed = [audio_dir::INPUT, audio_dir::OUTPUT].map(|dir| requests.by_session.remove(&(session, dir)));
        let clients: Vec<_> = removed.into_iter().flatten().flat_map(|selection| selection.entries.into_values()).collect();
        requests.unbound.extend(clients.iter().map(|client| (session, client.clone())));
        requests.closed.push(session);
        requests.changed = true;
        drop(requests);
        self.wake_control.notify_one();
        self.wake_watch.notify_one();
        clients.into_iter().map(|client| client.slot.begin_replace(None)).collect()
    }
}

/// Registers the unified MakepadOS audio host (PCI HDA if present on x86_64, plus USB Audio on
/// all architectures) on `makepad_hal::audio_host` and spawns its control thread and its stall
/// watch. `stalled` hears of a session whose callback has held a device's thread for that long: it
/// has the app ended.
pub fn init(pal: &'static KernelPalTable, stalled: fn(u32, Duration)) {
    let host = Arc::new(Host::new(|| makepad_hal::Hal::global().post(makepad_hal::HostMsg::AudioDevices)));
    audio_host::register(host.clone());
    let watched = host.clone();
    if let Err(e) = thread::Builder::new().name("audio-stalls".into()).spawn(move || watched.watch_stalls(stalled)) {
        eprintln!("[audio] stall watch: {e}");
    }
    if let Err(e) = thread::Builder::new().name("audio-control".into()).spawn(move || {
        #[cfg(feature = "pci-hda")]
        let mut cards = hda::probe_all(pal);
        #[cfg(feature = "pci-hda")]
        let clock = hda::PalClock::new(pal);

        let watched = {
            let host = host.clone();
            watch_usb_topology(pal, "audio-hotplug", move || host.notify_control())
        };
        #[cfg(feature = "pci-hda")]
        let watched = watched && cards.is_empty();
        let mut usb = UsbAudioManager::new(Arc::new(PalUsbAudioBackend { pal }), USB_IO_TIMEOUT_NS);
        usb.refresh();
        host.publish(
            #[cfg(feature = "pci-hda")]
            &cards,
            &usb,
        );

        let mut routes = Routes::new();
        loop {
            let guard = host.requests.lock().unwrap();
            let mut requests = if watched {
                host.wake_control.wait_while(guard, |r| !r.changed).unwrap()
            } else {
                host.wake_control.wait_timeout_while(guard, CONTROL_POLL_INTERVAL, |r| !r.changed).unwrap().0
            };
            if std::mem::take(&mut requests.changed) {
                routes = requests.routes();
            }
            drop(requests);

            let mut changed = usb.refresh();
            changed |= usb.reconcile(&routes, &host);

            #[cfg(feature = "pci-hda")]
            for card in &mut cards {
                changed |= card.poll_and_reconcile(&routes, &clock);
            }

            if changed {
                host.publish(
                    #[cfg(feature = "pci-hda")]
                    &cards,
                    &usb,
                );
            }
        }
    }) {
        eprintln!("[audio] control thread: {e}");
    }
}

// --- PCI Intel HDA backend (x86_64) -------------------------------------------------------------

#[cfg(feature = "pci-hda")]
mod hda {
    use super::{Callbacks, Routes, HANDOFF_WAIT};
    use intel_hda::{
        regs, AudioEndpoint, EndpointDir, HdaController, HdaError, HdaStream, DEFAULT_PERIODS,
        DEFAULT_PERIOD_FRAMES,
    };
    use makepad_hal::media::{audio_dir, AudioBlock, AudioDeviceInfo, AudioEntry};
    use makepad_os_core::{
        abi::{KernelPalTable, PciDeviceDesc, DMA_FLAG_BELOW_4G},
        drv::{Clock, DmaAlloc, DmaMem, Mmio},
        hal::HalError,
        pci::{ConfigAccess, PCI_BAR_IO},
    };
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::Duration;

    #[derive(Clone, Copy)]
    pub(super) struct PalMmio {
        base_va: u64,
    }

    impl PalMmio {
        const fn from_va(base_va: u64) -> Self {
            Self { base_va }
        }
    }

    impl Mmio for PalMmio {
        fn r8(&self, off: u32) -> u8 {
            // SAFETY: `base_va + off` lies inside the mapped PCI HDA MMIO BAR.
            unsafe { ((self.base_va + u64::from(off)) as *const u8).read_volatile() }
        }
        fn r16(&self, off: u32) -> u16 {
            // SAFETY: as for `r8`.
            unsafe { ((self.base_va + u64::from(off)) as *const u16).read_volatile() }
        }
        fn r32(&self, off: u32) -> u32 {
            // SAFETY: as for `r8`.
            unsafe { ((self.base_va + u64::from(off)) as *const u32).read_volatile() }
        }
        fn w8(&self, off: u32, v: u8) {
            // SAFETY: as for `r8`.
            unsafe { ((self.base_va + u64::from(off)) as *mut u8).write_volatile(v) }
        }
        fn w16(&self, off: u32, v: u16) {
            // SAFETY: as for `r8`.
            unsafe { ((self.base_va + u64::from(off)) as *mut u16).write_volatile(v) }
        }
        fn w32(&self, off: u32, v: u32) {
            // SAFETY: as for `r8`.
            unsafe { ((self.base_va + u64::from(off)) as *mut u32).write_volatile(v) }
        }
    }

    static NEVER_WOKEN: AtomicU32 = AtomicU32::new(0);
    const SPIN_WAIT_NS: u64 = 15_000;

    #[derive(Clone, Copy)]
    pub(super) struct PalClock {
        pal: &'static KernelPalTable,
    }

    impl PalClock {
        pub(super) const fn new(pal: &'static KernelPalTable) -> Self {
            Self { pal }
        }
    }

    impl Clock for PalClock {
        fn now_ns(&self) -> u64 {
            (self.pal.monotonic_ns)()
        }

        fn wait(&self, ns: u64) {
            if ns == 0 {
                return;
            }
            let start = self.now_ns();
            loop {
                let elapsed = self.now_ns().wrapping_sub(start);
                if elapsed >= ns {
                    break;
                }
                let rem = ns - elapsed;
                if rem >= SPIN_WAIT_NS {
                    if (self.pal.futex_wait)(NEVER_WOKEN.as_ptr(), 0, rem.min(i64::MAX as u64) as i64)
                        == super::EINVAL
                    {
                        core::hint::spin_loop();
                    }
                } else {
                    core::hint::spin_loop();
                }
            }
        }
    }

    struct PalHdaTransport {
        pal: &'static KernelPalTable,
        index: u32,
    }

    impl ConfigAccess for PalHdaTransport {
        fn read32(&self, off: u16) -> u32 {
            let mut value = u32::MAX;
            (self.pal.pci_config_read32)(self.index, off, &mut value);
            value
        }
        fn write32(&self, off: u16, value: u32) {
            (self.pal.pci_config_write32)(self.index, off, value);
        }
    }

    struct Dma {
        va: usize,
        bus: u64,
        len: usize,
    }

    impl Dma {
        fn addr(&self, off: usize, len: usize) -> usize {
            assert!(off <= self.len && len <= self.len - off);
            self.va + off
        }
    }

    impl DmaMem for Dma {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.len
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            let addr = self.addr(off, dst.len());
            // SAFETY: the live PAL mapping covers this range and is disjoint from dst.
            unsafe { std::ptr::copy_nonoverlapping(addr as *const u8, dst.as_mut_ptr(), dst.len()) }
        }
        fn write(&self, off: usize, src: &[u8]) {
            let addr = self.addr(off, src.len());
            // SAFETY: the live PAL mapping covers the completed period and is disjoint from src.
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, src.len()) }
        }
        fn r32(&self, off: usize) -> u32 {
            let addr = self.addr(off, 4);
            assert_eq!(addr % 4, 0);
            // SAFETY: an aligned little-endian word in the live DMA mapping.
            unsafe { (addr as *const u32).read_volatile() }
        }
        fn w32(&self, off: usize, value: u32) {
            let addr = self.addr(off, 4);
            assert_eq!(addr % 4, 0);
            // SAFETY: as for r32.
            unsafe { (addr as *mut u32).write_volatile(value) }
        }
        fn r64(&self, off: usize) -> u64 {
            let addr = self.addr(off, 8);
            assert_eq!(addr % 8, 0);
            // SAFETY: an aligned little-endian word in the live DMA mapping.
            unsafe { (addr as *const u64).read_volatile() }
        }
        fn w64(&self, off: usize, value: u64) {
            let addr = self.addr(off, 8);
            assert_eq!(addr % 8, 0);
            // SAFETY: as for r64.
            unsafe { (addr as *mut u64).write_volatile(value) }
        }
    }

    impl DmaAlloc for PalHdaTransport {
        type Buf = Dma;
        fn alloc(&mut self, len: usize, below_4g: bool) -> Result<Dma, HalError> {
            let mut va = 0;
            let mut bus = 0;
            let flags = if below_4g { DMA_FLAG_BELOW_4G } else { 0 };
            if (self.pal.dma_alloc)(len, flags, &mut va, &mut bus) != 0 || va == 0 {
                return Err(HalError::OutOfMemory);
            }
            Ok(Dma { va: va as usize, bus, len })
        }
        fn free(&mut self, buf: Dma) {
            (self.pal.dma_free)(buf.va as u64);
        }
    }

    struct Stream {
        ring: (u8, HdaStream<Dma>),
        status_register: u32,
    }

    const FRAMES: usize = DEFAULT_PERIOD_FRAMES;
    const RING_FRAMES: usize = FRAMES * DEFAULT_PERIODS;
    const IRQ_TIMEOUT_NS: i64 = 5_000_000;
    type Planes = [[f32; FRAMES]; 2];

    #[cfg_attr(relax, makepad::rt_audio)]
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, panic, reason = "the app callback is a registered fn pointer; both planes are fixed arrays"))]
    fn call_entry(entry: &AudioEntry, device: u64, sample_time: f64, host_time: u64, pcm: &mut Planes) {
        let mut planes = [pcm[0].as_mut_ptr(), pcm[1].as_mut_ptr()];
        let mut block = AudioBlock {
            device,
            sample_rate: 48_000.,
            sample_time,
            host_time,
            rate_scalar: 1.,
            has_time: 1,
            frames: FRAMES as u32,
            channels: 2,
            planes: planes.as_mut_ptr(),
        };
        // SAFETY: the caller holds its EntrySlot. Both scratch planes and the pointer
        // array live for this call and have the exact dimensions in the block.
        unsafe { entry.call(&mut block) }
    }

    struct PumpEndpoint {
        device: u64,
        dir: EndpointDir,
        stream: Option<Stream>,
        callbacks: Callbacks,
        period: usize,
    }

    impl PumpEndpoint {
        #[cfg_attr(relax, makepad::rt_audio)]
        #[cfg_attr(relax, makepad::allow_effect(panic, unbounded_loop, reason = "ring arithmetic on fixed periods; the sample loops run over one period and the registered callbacks"))]
        fn pump(&mut self, mmio: PalMmio, wall_ticks: u64, now: u64, scratch: &mut Planes, mix: &mut Planes) {
            let Some(active) = &mut self.stream else { return };
            if mmio.r8(active.status_register) & 4 != 0 {
                mmio.w8(active.status_register, 4);
            }
            let stream = &mut active.ring.1;
            let pos = stream.hw_pos_bytes(&mmio, None) as usize / 4;
            let behind = (pos + RING_FRAMES - self.period * FRAMES) % RING_FRAMES;
            let mut offset = -(behind as i64);
            if matches!(self.dir, EndpointDir::Output) {
                offset += RING_FRAMES as i64;
            }
            let mut timestamp = || {
                let frame = wall_ticks as f64 / 500.0 + offset as f64;
                let ns = now.saturating_add_signed(offset * 1_000_000_000 / 48_000);
                offset += FRAMES as i64;
                (frame, ns)
            };
            let callbacks = &self.callbacks;
            let device = self.device;
            let periods = match self.dir {
                EndpointDir::Output => stream.pump_output(&mmio, None, |samples| {
                    let (frame, ns) = timestamp();
                    mix.fill([0.; FRAMES]);
                    for slot in callbacks {
                        scratch.fill([0.; FRAMES]);
                        slot.with(|e| call_entry(e, device, frame, ns, scratch));
                        for (dst, src) in mix.iter_mut().flatten().zip(scratch.iter().flatten()) {
                            *dst += *src;
                        }
                    }
                    for (i, pair) in samples.chunks_exact_mut(2).enumerate() {
                        for ch in 0..2 {
                            pair[ch] = (mix[ch][i].clamp(-1., 1.) * 32767.) as i16;
                        }
                    }
                }),
                EndpointDir::Input => stream.pump_input(&mmio, None, |samples| {
                    let (frame, ns) = timestamp();
                    for slot in callbacks {
                        slot.with(|e| {
                            for (i, pair) in samples.chunks_exact(2).enumerate() {
                                scratch[0][i] = f32::from(pair[0]) / 32768.;
                                scratch[1][i] = f32::from(pair[1]) / 32768.;
                            }
                            call_entry(e, device, frame, ns, scratch);
                        });
                    }
                }),
            };
            self.period = (self.period + periods) % DEFAULT_PERIODS;
        }
    }

    struct Change {
        endpoint: usize,
        replace_stream: bool,
        stream: Option<Stream>,
        callbacks: Callbacks,
        done: bool,
    }

    #[derive(Default)]
    struct Mailbox {
        change: Mutex<Option<Change>>,
        returned: Condvar,
        pending: AtomicBool,
    }

    struct Pump {
        mailbox: Arc<Mailbox>,
        thread: thread::Thread,
    }

    impl Pump {
        fn begin_exchange(&self, change: Change) {
            *self.mailbox.change.lock().unwrap() = Some(change);
            self.mailbox.pending.store(true, Ordering::Release);
            self.thread.unpark();
        }

        /// The change the pump has made, with what it replaced. None while the pump is inside a
        /// callback longer than `wait`.
        fn finish_exchange(&self, wait: Duration) -> Option<Change> {
            let slot = self.mailbox.change.lock().unwrap();
            let mut slot = self.mailbox.returned.wait_timeout_while(slot, wait, |s| s.as_ref().is_some_and(|c| !c.done)).unwrap().0;
            slot.take_if(|c| c.done)
        }

        fn start(
            pal: &'static KernelPalTable,
            mmio: PalMmio,
            mut irq: Option<u32>,
            mut endpoints: Vec<PumpEndpoint>,
        ) -> std::io::Result<Self> {
            let mailbox = Arc::new(Mailbox::default());
            let inbox = mailbox.clone();
            let mut active = Vec::with_capacity(endpoints.len());
            let thread = thread::Builder::new()
                .name("hda-pcm".into())
                .spawn(move || {
                    let mut last = mmio.r32(regs::REG_WALCLK);
                    let mut ticks = u64::from(last);
                    let mut seq = 0;
                    let mut scratch = [[0.; FRAMES]; 2];
                    let mut mix = [[0.; FRAMES]; 2];
                    loop {
                        if inbox.pending.load(Ordering::Acquire) {
                            let slot = if active.is_empty() {
                                Some(inbox.change.lock().unwrap())
                            } else {
                                inbox.change.try_lock().ok()
                            };
                            if let Some(mut slot) = slot {
                                if let Some(c) = slot.as_mut() {
                                    let ep = &mut endpoints[c.endpoint];
                                    if c.replace_stream {
                                        std::mem::swap(&mut ep.stream, &mut c.stream);
                                        ep.period = 0;
                                        if ep.stream.is_some() {
                                            active.push(c.endpoint);
                                        } else {
                                            active.retain(|i| *i != c.endpoint);
                                        }
                                    }
                                    std::mem::swap(&mut ep.callbacks, &mut c.callbacks);
                                    c.done = true;
                                    inbox.pending.store(false, Ordering::Release);
                                    inbox.returned.notify_one();
                                }
                            }
                        }
                        let wall = mmio.r32(regs::REG_WALCLK);
                        ticks += u64::from(wall.wrapping_sub(last));
                        last = wall;
                        let now = (pal.monotonic_ns)();
                        for &idx in &active {
                            endpoints[idx].pump(mmio, ticks, now, &mut scratch, &mut mix);
                        }
                        if active.is_empty() {
                            thread::park();
                        } else if let Some(handle) = irq {
                            let result = (pal.pci_irq_wait)(handle, seq, IRQ_TIMEOUT_NS);
                            match result {
                                n if n >= 0 => seq = n as u32,
                                -110 | -4 => {}
                                _ => irq = None,
                            }
                        } else {
                            thread::park_timeout(Duration::from_nanos(IRQ_TIMEOUT_NS as u64));
                        }
                    }
                })?
                .thread()
                .clone();
            Ok(Self { mailbox, thread })
        }
    }

    fn direction(ep: &AudioEndpoint) -> u32 {
        match ep.dir {
            EndpointDir::Input => audio_dir::INPUT,
            EndpointDir::Output => audio_dir::OUTPUT,
        }
    }

    struct Route {
        id: u64,
        callbacks: Callbacks,
        failed: bool,
        stopping: Option<u8>,
    }

    pub(super) struct Card {
        controller: HdaController<PalMmio, PalHdaTransport>,
        transport: PalHdaTransport,
        pump: Pump,
        routes: Vec<Route>,
        /// The pump has not made the last change yet: it is inside a callback.
        exchanging: bool,
        poll_error: Option<HdaError>,
    }

    pub(super) fn probe_all(pal: &'static KernelPalTable) -> Vec<Card> {
        let mut cards = Vec::new();
        for pci in 0..(pal.pci_device_count)() {
            let mut desc = PciDeviceDesc::default();
            if (pal.pci_device_info)(pci, &mut desc) == 0 && (desc.class, desc.subclass) == (4, 3) {
                match Card::probe(pal, pci, desc, cards.len() as u8) {
                    Ok(card) => cards.push(card),
                    Err(error) => eprintln!(
                        "[hda] PCI function {pci} {:04x}:{:04x} at {:04x}:{:02x}:{:02x}.{}: {error}",
                        desc.vendor_id, desc.device_id, desc.addr.segment, desc.addr.bus,
                        desc.addr.dev, desc.addr.func,
                    ),
                }
            }
        }
        cards
    }

    impl Card {
        fn probe(
            pal: &'static KernelPalTable,
            pci: u32,
            desc: PciDeviceDesc,
            ordinal: u8,
        ) -> Result<Self, String> {
            let mut va = 0;
            let mut size = 0;
            if desc.bars[0].flags & PCI_BAR_IO != 0
                || (pal.pci_map_bar)(pci, 0, 0, &mut va, &mut size) != 0
                || va == 0
                || va % 8 != 0
                || size < u64::from(regs::sd_base(30))
                || va.checked_add(size).is_none()
            {
                return Err("unavailable HDA register BAR".into());
            }
            let mmio = PalMmio::from_va(va);
            let mut transport = PalHdaTransport { pal, index: pci };
            let cfg = PalHdaTransport { pal, index: pci };
            let controller =
                HdaController::probe_and_init(ordinal, mmio, &cfg, &mut transport, &PalClock::new(pal))
                    .map_err(|e| format!("{e:x?} pci_cmd={:#06x}", cfg.read16(4)))?;
            let mut handle = 0;
            let irq = ((pal.pci_enable_irq)(pci, 0, &mut handle) == 0).then_some(handle);
            let addr = desc.addr;
            let bdf = (u64::from(addr.segment) << 16)
                | (u64::from(addr.bus) << 8)
                | (u64::from(addr.dev) << 3)
                | u64::from(addr.func);
            let mut routes = Vec::new();
            let mut endpoints = Vec::new();
            for ep in controller.endpoints() {
                let id = (bdf << 16) | (u64::from(ep.cad) << 8) | u64::from(ep.pin_nid);
                routes.push(Route { id, callbacks: Vec::new(), failed: false, stopping: None });
                endpoints.push(PumpEndpoint {
                    device: id,
                    dir: ep.dir,
                    stream: None,
                    callbacks: Vec::new(),
                    period: 0,
                });
            }
            println!(
                "[hda] {:04x}:{:04x} at {:04x}:{:02x}:{:02x}.{}: {} endpoints",
                desc.vendor_id,
                desc.device_id,
                addr.segment,
                addr.bus,
                addr.dev,
                addr.func,
                routes.len()
            );
            let pump = match Pump::start(pal, mmio, irq, endpoints) {
                Ok(pump) => pump,
                Err(error) => {
                    controller.shutdown(&mut transport, &PalClock::new(pal));
                    return Err(error.to_string());
                }
            };
            Ok(Self { controller, transport, pump, routes, exchanging: false, poll_error: None })
        }

        pub(super) fn push_devices(&self, devices: &mut Vec<AudioDeviceInfo>, default: &mut [bool; 2]) {
            for (ep, route) in self.controller.endpoints().iter().zip(&self.routes) {
                if ep.connected {
                    let kind = direction(ep);
                    let is_default = !route.failed && std::mem::take(&mut default[kind as usize]);
                    devices.push(AudioDeviceInfo {
                        id: route.id,
                        kind,
                        is_default,
                        has_failed: route.failed,
                        channels: 2,
                        name: ep.default_device_name.clone(),
                    });
                }
            }
        }

        pub(super) fn poll_and_reconcile(&mut self, wanted: &Routes, clock: &PalClock) -> bool {
            let mut changed = false;
            match self.controller.poll_events(clock) {
                Ok(dirty) => {
                    changed |= dirty;
                    self.poll_error = None;
                }
                Err(error) if self.poll_error != Some(error) => {
                    eprintln!("[hda] controller {}: {error:?}", self.transport.index);
                    self.poll_error = Some(error);
                }
                Err(_) => {}
            }
            changed | self.reconcile(wanted, clock)
        }

        /// Takes back what the pump's last change replaced. False: it has not made it yet.
        fn finish_exchange(&mut self, wait: Duration, clock: &PalClock) -> bool {
            let Some(change) = self.pump.finish_exchange(wait) else { return false };
            self.exchanging = false;
            if let Some(old) = change.stream {
                let route = &mut self.routes[change.endpoint];
                let tag = old.ring.0;
                if let Err(e) = self.controller.close_detached_stream(old.ring, &mut self.transport, clock) {
                    eprintln!("[hda] close {:#x}: {e:?}", route.id);
                    if e == HdaError::StreamResetTimeout {
                        route.stopping = Some(tag);
                    }
                }
            }
            true
        }

        fn reconcile(&mut self, wanted: &Routes, clock: &PalClock) -> bool {
            // The next poll comes back to a pump that is inside a callback.
            if self.exchanging && !self.finish_exchange(Duration::ZERO, clock) {
                return false;
            }
            let mut changed = false;
            for opening in [false, true] {
                for idx in 0..self.routes.len() {
                    let route = &mut self.routes[idx];
                    if let Some(tag) = route.stopping {
                        if opening {
                            continue;
                        }
                        match self.controller.close_stream(tag, &mut self.transport, clock) {
                            Err(HdaError::StreamResetTimeout) => continue,
                            result => {
                                if let Err(e) = result {
                                    eprintln!("[hda] disconnect {:#x}: {e:?}", route.id);
                                }
                                route.stopping = None;
                            }
                        }
                    }
                    let ep = &self.controller.endpoints()[idx];
                    let callbacks = wanted.get(&(direction(ep), route.id)).filter(|_| ep.connected);
                    let next = callbacks.map(Vec::as_slice).unwrap_or_default();
                    if opening == next.is_empty() {
                        continue;
                    }
                    if next.is_empty() && route.failed {
                        changed = true;
                        route.failed = false;
                    }
                    if next.len() == route.callbacks.len()
                        && next.iter().zip(&route.callbacks).all(|(a, b)| Arc::ptr_eq(a, b))
                    {
                        continue;
                    }
                    let mut stream = None;
                    if opening && route.callbacks.is_empty() {
                        let result = match ep.dir {
                            EndpointDir::Input => {
                                self.controller.open_input_detached(idx, &mut self.transport, clock)
                            }
                            EndpointDir::Output => {
                                self.controller.open_output_detached(idx, &mut self.transport, clock)
                            }
                        };
                        match result {
                            Ok(ring) => {
                                let sd = self.controller.stream_descriptor(ring.0).unwrap();
                                stream = Some(Stream {
                                    ring,
                                    status_register: regs::sd_base(sd) + regs::SD_STS,
                                });
                            }
                            Err(error) => {
                                if !route.failed {
                                    eprintln!("[hda] open {:#x}: {error:?}", route.id);
                                    route.failed = true;
                                    changed = true;
                                }
                                continue;
                            }
                        }
                    }
                    let replace_stream = stream.is_some() || !opening;
                    self.pump.begin_exchange(Change {
                        endpoint: idx,
                        stream,
                        replace_stream,
                        callbacks: next.to_vec(),
                        done: false,
                    });
                    self.exchanging = true;
                    route.callbacks = next.to_vec();
                    changed |= std::mem::take(&mut route.failed);
                    if !self.finish_exchange(HANDOFF_WAIT, clock) {
                        eprintln!("[hda] {:#x}: the pump is inside a callback; its change comes later", self.routes[idx].id);
                        return changed;
                    }
                }
            }
            changed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::sync::atomic::AtomicUsize;

    fn usb_info(dev_id: u32, dirs: u32, pb_ch: u8, cap_ch: u8, rates: u32, label: &[u8]) -> UsbAudioDeviceInfo {
        let mut name = [0u8; 32];
        let n = label.len().min(name.len());
        name[..n].copy_from_slice(&label[..n]);
        UsbAudioDeviceInfo {
            dev_id,
            dirs,
            vendor: 0x1209,
            product: dev_id as u16,
            uac_version: 2,
            playback_channels: pb_ch,
            capture_channels: cap_ch,
            rates,
            playback_bits: 16,
            capture_bits: 16,
            name,
            ..Default::default()
        }
    }

    fn rate_bit(hz: u32) -> u32 {
        1u32 << USB_AUDIO_RATES.iter().position(|&r| r == hz).unwrap()
    }

    /// The mock's monotonic clock: real time since `epoch`, never zero.
    fn mock_clock_ns(epoch: Instant) -> u64 {
        1_000_000 + epoch.elapsed().as_nanos() as u64
    }

    fn silent_output(is_default: bool) -> AudioDeviceInfo {
        AudioDeviceInfo {
            id: SILENT_OUTPUT_ID,
            kind: device_kind::OUTPUT,
            is_default,
            has_failed: false,
            channels: u32::from(SILENT_CHANNELS),
            name: SILENT_OUTPUT_NAME.into(),
        }
    }

    struct MockStream {
        dev_id: u32,
        dir: u32,
        rate: u32,
        channels: usize,
        disconnected: bool,
        playback_written: Vec<f32>,
        capture_queue: VecDeque<f32>,
    }

    #[derive(Default)]
    struct MockState {
        devices: Vec<UsbAudioDeviceInfo>,
        reject_rates: Vec<(u32, u32)>,
        next_handle: u32,
        streams: BTreeMap<u32, MockStream>,
        closed_handles: Vec<u32>,
    }

    struct MockUsbBackend {
        state: Mutex<MockState>,
        io_cv: Condvar,
        epoch: Instant,
    }

    impl MockUsbBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(MockState { next_handle: 1, ..Default::default() }),
                io_cv: Condvar::new(),
                epoch: Instant::now(),
            })
        }

        fn set_devices(&self, devices: Vec<UsbAudioDeviceInfo>) {
            self.state.lock().unwrap().devices = devices;
        }

        fn disconnect_device(&self, dev_id: u32) {
            let mut st = self.state.lock().unwrap();
            st.devices.retain(|d| d.dev_id != dev_id);
            for stream in st.streams.values_mut() {
                if stream.dev_id == dev_id {
                    stream.disconnected = true;
                }
            }
            self.io_cv.notify_all();
        }

        fn push_capture(&self, dev_id: u32, samples: &[f32]) {
            let mut st = self.state.lock().unwrap();
            for stream in st.streams.values_mut() {
                if stream.dev_id == dev_id && stream.dir == USB_AUDIO_DIR_CAPTURE {
                    stream.capture_queue.extend(samples.iter().copied());
                }
            }
            self.io_cv.notify_all();
        }

        fn playback_samples(&self, dev_id: u32) -> Vec<f32> {
            let st = self.state.lock().unwrap();
            st.streams
                .values()
                .find(|s| s.dev_id == dev_id && s.dir == USB_AUDIO_DIR_PLAYBACK)
                .map(|s| s.playback_written.clone())
                .unwrap_or_default()
        }

        fn open_stream_count(&self) -> usize {
            self.state.lock().unwrap().streams.len()
        }

        fn opened_rate(&self, dev_id: u32, dir: u32) -> Option<u32> {
            self.state
                .lock()
                .unwrap()
                .streams
                .values()
                .find(|s| s.dev_id == dev_id && s.dir == dir)
                .map(|s| s.rate)
        }
    }

    impl UsbAudioBackend for MockUsbBackend {
        fn list_devices(&self) -> Vec<UsbAudioDeviceInfo> {
            self.state.lock().unwrap().devices.clone()
        }

        fn open(&self, dev_id: u32, dir: u32, rate: u32, channels: u16) -> Result<u32, i32> {
            let mut st = self.state.lock().unwrap();
            if !st.devices.iter().any(|d| d.dev_id == dev_id) {
                return Err(ENODEV);
            }
            if st.reject_rates.contains(&(dev_id, rate)) {
                return Err(EINVAL);
            }
            let handle = st.next_handle;
            st.next_handle += 1;
            st.streams.insert(
                handle,
                MockStream {
                    dev_id,
                    dir,
                    rate,
                    channels: usize::from(channels),
                    disconnected: false,
                    playback_written: Vec::new(),
                    capture_queue: VecDeque::new(),
                },
            );
            Ok(handle)
        }

        fn io(&self, handle: u32, samples: &mut [f32], frames: usize, timeout_ns: i64) -> Result<usize, i32> {
            let mut st = self.state.lock().unwrap();
            let timeout = Duration::from_nanos(timeout_ns.max(0) as u64);
            let deadline = Instant::now() + timeout;
            loop {
                let Some(stream) = st.streams.get_mut(&handle) else { return Err(ENODEV) };
                if stream.disconnected {
                    return Err(ENODEV);
                }
                let ch = stream.channels;
                if stream.dir == USB_AUDIO_DIR_PLAYBACK {
                    let max_kept = USB_PERIOD_FRAMES * 8 * ch;
                    let chunk = &samples[..frames * ch];
                    let over = stream.playback_written.len().saturating_add(chunk.len()).saturating_sub(max_kept);
                    if over > 0 {
                        let drop_n = over.min(stream.playback_written.len());
                        stream.playback_written.drain(..drop_n);
                        stream.playback_written.extend_from_slice(chunk);
                        // Gentle pacing once the buffer window is full so callbacks don't spin at 100% CPU.
                        let (next_st, _) = self.io_cv.wait_timeout(st, Duration::from_millis(1)).unwrap();
                        st = next_st;
                        let Some(stream) = st.streams.get(&handle) else { return Err(ENODEV) };
                        if stream.disconnected {
                            return Err(ENODEV);
                        }
                    } else {
                        stream.playback_written.extend_from_slice(chunk);
                    }
                    self.io_cv.notify_all();
                    return Ok(frames);
                } else {
                    let avail_frames = stream.capture_queue.len() / ch;
                    if avail_frames > 0 {
                        let take = avail_frames.min(frames);
                        for dst in &mut samples[..take * ch] {
                            *dst = stream.capture_queue.pop_front().unwrap();
                        }
                        return Ok(take);
                    }
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(ETIMEDOUT);
                }
                let (next_st, _) = self.io_cv.wait_timeout(st, deadline - now).unwrap();
                st = next_st;
            }
        }

        fn close(&self, handle: u32) -> Result<(), i32> {
            let mut st = self.state.lock().unwrap();
            st.streams.remove(&handle);
            st.closed_handles.push(handle);
            self.io_cv.notify_all();
            Ok(())
        }

        fn monotonic_ns(&self) -> u64 {
            mock_clock_ns(self.epoch)
        }
    }

    struct Harness {
        host: Arc<Host>,
        /// the changes told since the last look
        told: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        control: Option<JoinHandle<()>>,
    }

    impl Harness {
        /// Waits for the news of a change: once, and with the list already in place.
        fn hears_a_change(&self) {
            wait_until("the change told", || self.told.load(Ordering::Acquire) != 0);
            assert_eq!(self.told.swap(0, Ordering::AcqRel), 1);
        }

        fn start(backend: Arc<MockUsbBackend>) -> Self {
            let told = Arc::new(AtomicUsize::new(0));
            let tell = told.clone();
            let host = Arc::new(Host::new(move || { tell.fetch_add(1, Ordering::AcqRel); }));
            let stop = Arc::new(AtomicBool::new(false));
            let h = host.clone();
            let s = stop.clone();
            let control = thread::Builder::new()
                .name("test-audio-control".into())
                .spawn(move || {
                    let mut usb = UsbAudioManager::new(backend, 5_000_000);
                    usb.refresh();
                    h.publish(
                        #[cfg(feature = "pci-hda")]
                        &[],
                        &usb,
                    );
                    let mut routes = Routes::new();
                    while !s.load(Ordering::Acquire) {
                        let guard = h.requests.lock().unwrap();
                        let (mut requests, _) = h
                            .wake_control
                            .wait_timeout_while(guard, Duration::from_millis(5), |r| {
                                !r.changed && !s.load(Ordering::Acquire)
                            })
                            .unwrap();
                        if std::mem::take(&mut requests.changed) {
                            routes = requests.routes();
                        }
                        drop(requests);
                        if s.load(Ordering::Acquire) {
                            break;
                        }
                        let mut changed = usb.refresh();
                        changed |= usb.reconcile(&routes, &h);
                        if changed {
                            h.publish(
                                #[cfg(feature = "pci-hda")]
                                &[],
                                &usb,
                            );
                        }
                    }
                    usb.shutdown();
                })
                .unwrap();
            Self { host, told, stop, control: Some(control) }
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.host.notify_control();
            if let Some(handle) = self.control.take() {
                handle.join().unwrap();
            }
        }
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(2);
        while !cond() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn usb_audio_enumeration_hotplug_unplug_and_defaults() {
        let backend = MockUsbBackend::new();
        let harness = Harness::start(backend.clone());
        wait_until("the silent output listed", || harness.host.list_devices() == [silent_output(true)]);
        harness.hears_a_change();

        // Hot-plug a duplex USB audio interface (2ch out, 1ch in) and a playback-only DAC.
        backend.set_devices(vec![
            usb_info(1, USB_AUDIO_DIR_PLAYBACK | USB_AUDIO_DIR_CAPTURE, 2, 1, rate_bit(48_000), b"usb-audio 1209:0001"),
            usb_info(2, USB_AUDIO_DIR_PLAYBACK, 2, 0, rate_bit(44_100), b""),
        ]);
        wait_until("hot-plugged USB devices published", || harness.host.list_devices().len() == 4);
        harness.hears_a_change();

        let list = harness.host.list_devices();
        assert_eq!(list[0].id, usb_audio_device_id(1, audio_dir::INPUT));
        assert_eq!((list[0].kind, list[0].is_default, list[0].channels, list[0].name.as_str()), (device_kind::INPUT, true, 1, "usb-audio 1209:0001"));
        assert_eq!(list[1].id, usb_audio_device_id(1, audio_dir::OUTPUT));
        assert_eq!((list[1].kind, list[1].is_default, list[1].channels), (device_kind::OUTPUT, true, 2));
        assert_eq!(list[2].id, usb_audio_device_id(2, audio_dir::OUTPUT));
        assert_eq!((list[2].kind, list[2].is_default, list[2].name.as_str()), (device_kind::OUTPUT, false, "USB Audio 1209:0002"));
        assert_eq!(list[3], silent_output(false), "the silent output stays listed, after the hardware");
        // All USB IDs sit in the USB_AUDIO_ID_TAG namespace, disjoint from 48-bit HDA IDs; the
        // silent output's ID is in neither.
        for dev in &list[..3] {
            assert_eq!(dev.id & 0xFFFF_0000_0000_0000, USB_AUDIO_ID_TAG);
        }
        assert!(SILENT_OUTPUT_ID & 0xFFFF_0000_0000_0000 != USB_AUDIO_ID_TAG && SILENT_OUTPUT_ID >> 48 != 0);

        // Unplug device 1 -> device 2 becomes default output, told again.
        backend.disconnect_device(1);
        wait_until("unplugged USB device removed", || harness.host.list_devices().len() == 2);
        harness.hears_a_change();
        let after = harness.host.list_devices();
        assert_eq!(after[0].id, usb_audio_device_id(2, audio_dir::OUTPUT));
        assert!(after[0].is_default, "remaining output promoted to default");
        assert_eq!(after[1], silent_output(false));

        // The last hardware output gone: the silent output is the default.
        backend.disconnect_device(2);
        wait_until("last USB device removed", || harness.host.list_devices() == [silent_output(true)]);
        harness.hears_a_change();
    }

    #[test]
    fn usb_audio_playback_mixing_rate_fallback_and_capture_routing() {
        struct OutCtx {
            left: f32,
            right: f32,
            seen_rate: AtomicU64,
            calls: AtomicUsize,
        }
        extern "C" fn render(ctx: *mut c_void, block: *mut AudioBlock) {
            let ctx = unsafe { &*(ctx as *const OutCtx) };
            let b = unsafe { &mut *block };
            ctx.seen_rate.store(b.sample_rate as u64, Ordering::Relaxed);
            ctx.calls.fetch_add(1, Ordering::Relaxed);
            let frames = b.frames as usize;
            let l = unsafe { std::slice::from_raw_parts_mut(*b.planes, frames) };
            let r = unsafe { std::slice::from_raw_parts_mut(*b.planes.add(1), frames) };
            l.fill(ctx.left);
            r.fill(ctx.right);
        }

        struct InCtx {
            captured: Mutex<Vec<f32>>,
        }
        extern "C" fn capture(ctx: *mut c_void, block: *mut AudioBlock) {
            let ctx = unsafe { &*(ctx as *const InCtx) };
            let b = unsafe { &*block };
            let frames = b.frames as usize;
            let ch0 = unsafe { std::slice::from_raw_parts(*b.planes, frames) };
            let mut dst = ctx.captured.lock().unwrap();
            if dst.is_empty() {
                dst.extend_from_slice(ch0);
            }
        }

        let backend = MockUsbBackend::new();
        // Device 1 claims 48k and 44.1k, but its UAC2 clock rejects 48k -> must fall back to 44.1k.
        backend.state.lock().unwrap().reject_rates.push((1, 48_000));
        backend.set_devices(vec![usb_info(
            1,
            USB_AUDIO_DIR_PLAYBACK | USB_AUDIO_DIR_CAPTURE,
            2,
            1,
            rate_bit(48_000) | rate_bit(44_100),
            b"usb-audio 1209:0001",
        )]);
        let harness = Harness::start(backend.clone());
        wait_until("duplex device ready", || harness.host.list_devices().len() == 3);

        let out_id = usb_audio_device_id(1, audio_dir::OUTPUT);
        let in_id = usb_audio_device_id(1, audio_dir::INPUT);

        // Two playback sessions mixed onto the same USB output (0.25 + 0.5 = 0.75 L, -0.75 + -0.5 clamped to -1.0 R).
        let ctx_a = Box::new(OutCtx { left: 0.25, right: -0.75, seen_rate: AtomicU64::new(0), calls: AtomicUsize::new(0) });
        let ctx_b = Box::new(OutCtx { left: 0.50, right: -0.50, seen_rate: AtomicU64::new(0), calls: AtomicUsize::new(0) });
        let entry_a = unsafe { AudioEntry::from_cmd(render as *const () as u64, (&*ctx_a as *const OutCtx) as u64) };
        let entry_b = unsafe { AudioEntry::from_cmd(render as *const () as u64, (&*ctx_b as *const OutCtx) as u64) };

        harness.host.set_entry(10, audio_dir::OUTPUT, 0, entry_a).finish();
        harness.host.set_entry(11, audio_dir::OUTPUT, 0, entry_b).finish();
        harness.host.use_devices(10, audio_dir::OUTPUT, 0, &[out_id]);
        harness.host.use_devices(11, audio_dir::OUTPUT, 0, &[out_id]);

        wait_until("mixed playback samples reach USB backend", || {
            let pcm = backend.playback_samples(1);
            pcm.chunks_exact(2).any(|pair| (pair[0] - 0.75).abs() < 1e-5 && (pair[1] + 1.0).abs() < 1e-5)
        });
        assert_eq!(backend.opened_rate(1, USB_AUDIO_DIR_PLAYBACK), Some(44_100), "UAC2 clock fallback picked 44.1 kHz");
        assert_eq!(ctx_a.seen_rate.load(Ordering::Relaxed), 44_100);

        // Capture session: push 256 mono samples in two 128-frame chunks and verify planar delivery.
        let in_ctx = Box::new(InCtx { captured: Mutex::new(Vec::new()) });
        let in_entry = unsafe { AudioEntry::from_cmd(capture as *const () as u64, (&*in_ctx as *const InCtx) as u64) };
        harness.host.set_entry(12, audio_dir::INPUT, 0, in_entry).finish();
        harness.host.use_devices(12, audio_dir::INPUT, 0, &[in_id]);
        wait_until("capture stream opened", || backend.opened_rate(1, USB_AUDIO_DIR_CAPTURE).is_some());

        let chunk1: Vec<f32> = (0..128).map(|i| (i as f32) / 256.0).collect();
        let chunk2: Vec<f32> = (128..256).map(|i| -((i as f32) / 256.0)).collect();
        backend.push_capture(1, &chunk1);
        backend.push_capture(1, &chunk2);

        wait_until("capture callback received full 256-frame block", || in_ctx.captured.lock().unwrap().len() == USB_PERIOD_FRAMES);
        let got = in_ctx.captured.lock().unwrap().clone();
        assert!((got[0] - 0.0).abs() < 1e-6);
        assert!((got[64] - 0.25).abs() < 1e-6);
        assert!((got[128] + 0.5).abs() < 1e-6);

        // Retire entries before dropping contexts.
        harness.host.session_closed(10);
        harness.host.session_closed(11);
        harness.host.session_closed(12);
        wait_until("all USB streams closed after sessions end", || backend.open_stream_count() == 0);
    }

    #[test]
    fn usb_audio_disconnect_recovery_and_callback_retirement() {
        struct GateCtx {
            calls: AtomicUsize,
            in_callback: AtomicBool,
            retired: AtomicBool,
        }
        extern "C" fn tracked_out(ctx: *mut c_void, block: *mut AudioBlock) {
            let ctx = unsafe { &*(ctx as *const GateCtx) };
            assert!(!ctx.retired.load(Ordering::Acquire), "callback invoked after retirement");
            ctx.in_callback.store(true, Ordering::Release);
            let b = unsafe { &mut *block };
            let l = unsafe { std::slice::from_raw_parts_mut(*b.planes, b.frames as usize) };
            l.fill(0.125);
            ctx.calls.fetch_add(1, Ordering::Relaxed);
            ctx.in_callback.store(false, Ordering::Release);
        }

        let backend = MockUsbBackend::new();
        backend.set_devices(vec![usb_info(5, USB_AUDIO_DIR_PLAYBACK, 2, 0, rate_bit(48_000), b"usb-audio 1209:0005")]);
        let harness = Harness::start(backend.clone());
        wait_until("device 5 listed", || harness.host.list_devices().len() == 2);

        let dev5 = usb_audio_device_id(5, audio_dir::OUTPUT);
        let ctx = Box::new(GateCtx {
            calls: AtomicUsize::new(0),
            in_callback: AtomicBool::new(false),
            retired: AtomicBool::new(false),
        });
        let entry = unsafe { AudioEntry::from_cmd(tracked_out as *const () as u64, (&*ctx as *const GateCtx) as u64) };
        harness.host.set_entry(20, audio_dir::OUTPUT, 0, entry).finish();
        harness.host.use_devices(20, audio_dir::OUTPUT, 0, &[dev5]);
        wait_until("playback callback running", || ctx.calls.load(Ordering::Relaxed) >= 2);

        // `set_entry(..., None)` must retire the callback synchronously.
        harness.host.set_entry(20, audio_dir::OUTPUT, 0, None).finish();
        ctx.retired.store(true, Ordering::Release);
        assert!(!ctx.in_callback.load(Ordering::Acquire));
        let count_at_retire = ctx.calls.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(15));
        assert_eq!(ctx.calls.load(Ordering::Relaxed), count_at_retire, "zero callbacks after set_entry(None)");

        // Reinstall and unplug device 5 mid-stream -> worker exits, handle closes, device disappears.
        ctx.retired.store(false, Ordering::Release);
        let entry2 = unsafe { AudioEntry::from_cmd(tracked_out as *const () as u64, (&*ctx as *const GateCtx) as u64) };
        harness.host.set_entry(20, audio_dir::OUTPUT, 0, entry2).finish();
        wait_until("callback resumed", || ctx.calls.load(Ordering::Relaxed) > count_at_retire);

        backend.disconnect_device(5);
        wait_until("unplugged stream closed and device removed", || {
            backend.open_stream_count() == 0 && harness.host.list_devices() == [silent_output(true)]
        });
        wait_until("the changes told", || harness.told.load(Ordering::Acquire) != 0);

        // Replug as device 6 -> streams cleanly again, then `session_closed` retires callback.
        backend.set_devices(vec![usb_info(6, USB_AUDIO_DIR_PLAYBACK, 2, 0, rate_bit(48_000), b"usb-audio 1209:0006")]);
        wait_until("replugged device 6 listed", || harness.host.list_devices().len() == 2);
        let dev6 = usb_audio_device_id(6, audio_dir::OUTPUT);
        let before_replug = ctx.calls.load(Ordering::Relaxed);
        harness.host.use_devices(20, audio_dir::OUTPUT, 0, &[dev6]);
        wait_until("replugged device 6 streaming", || ctx.calls.load(Ordering::Relaxed) > before_replug);

        harness.host.session_closed(20);
        ctx.retired.store(true, Ordering::Release);
        let count_after_close = ctx.calls.load(Ordering::Relaxed);
        wait_until("replugged stream closed on session_closed", || backend.open_stream_count() == 0);
        assert_eq!(ctx.calls.load(Ordering::Relaxed), count_after_close, "zero callbacks after session_closed");
        assert!(backend.state.lock().unwrap().closed_handles.len() >= 2, "every opened USB handle was closed");
    }

    /// A callback that does not return holds its own device only, and is reported: soon once its
    /// session is closed. Its device goes on for the others when it has returned.
    #[test]
    fn a_stalled_callback_holds_no_other_device_and_is_given_up() {
        #[derive(Default)]
        struct Ctx {
            stall: AtomicBool,
            calls: AtomicUsize,
        }
        extern "C" fn out(ctx: *mut c_void, _: *mut AudioBlock) {
            let ctx = unsafe { &*(ctx as *const Ctx) };
            ctx.calls.fetch_add(1, Ordering::Release);
            while ctx.stall.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
        }
        let backend = MockUsbBackend::new();
        backend.set_devices(vec![usb_info(5, USB_AUDIO_DIR_PLAYBACK, 2, 0, rate_bit(48_000), b"usb-audio 1209:0005")]);
        let harness = Harness::start(backend.clone());
        wait_until("device 5 listed", || harness.host.list_devices().len() == 2);
        let dev5 = usb_audio_device_id(5, audio_dir::OUTPUT);
        let [stuck, silent, next] = [true, false, false].map(|stall| Ctx { stall: AtomicBool::new(stall), ..Default::default() });
        let play = |session, ctx: &Ctx, device| {
            let entry = unsafe { AudioEntry::from_cmd(out as *const () as u64, ctx as *const Ctx as u64) };
            harness.host.set_entry(session, audio_dir::OUTPUT, 0, entry).finish();
            harness.host.use_devices(session, audio_dir::OUTPUT, 0, &[device]);
        };
        let calls = |ctx: &Ctx| ctx.calls.load(Ordering::Acquire);

        play(7, &stuck, dev5);
        wait_until("the callback stalls", || calls(&stuck) == 1);
        let (mut stalls, start) = (Stalls::default(), Instant::now());
        let mut look = |after| stalls.look(&mut harness.host.requests.lock().unwrap(), start + after);
        assert_eq!(look(Duration::ZERO), []);
        assert_eq!(look(STALLED - STALL_LOOK), []);
        assert_eq!(look(STALLED), [(7, STALLED)]);
        assert_eq!(look(STALLED * 2), [], "told once");

        // Its session closes: the entry stays until the callback has returned.
        let mut retiring = harness.host.session_closed(7);
        assert!(retiring.iter_mut().all(|entry| !entry.try_finish()));
        play(8, &next, dev5);
        play(9, &silent, SILENT_OUTPUT_ID);
        wait_until("another device plays", || calls(&silent) >= 2);
        assert_eq!(calls(&next), 0);

        stuck.stall.store(false, Ordering::Release);
        wait_until("the entry retires", || retiring.iter_mut().all(|entry| entry.try_finish()));
        wait_until("its device plays on", || calls(&next) >= 2);
        assert_eq!(calls(&stuck), 1);
        for session in [8, 9] {
            for entry in harness.host.session_closed(session) { entry.finish(); }
        }

        // A call that begins as its session closes has less time.
        let client = Arc::new(Client::default());
        client.turns.store(1, Ordering::Relaxed);
        let mut requests = Requests { unbound: vec![(3, client.clone())], closed: vec![3], ..Default::default() };
        let mut stalls = Stalls::default();
        assert_eq!(stalls.look(&mut requests, start), []);
        assert_eq!(stalls.look(&mut requests, start + STALLED_CLOSED), [(3, STALLED_CLOSED)]);
        client.turns.store(2, Ordering::Relaxed);
        assert_eq!(stalls.look(&mut requests, start + STALLED), []);
        assert!(stalls.0.is_empty(), "a closed session's client goes once it has returned");

        // A session that moves to another device while a call is stuck on the last one.
        let host = &harness.host;
        let client = || host.requests.lock().unwrap().by_session[&(4, audio_dir::OUTPUT)].entries[&0].clone();
        let look = |stalls: &mut Stalls, after| stalls.look(&mut host.requests.lock().unwrap(), start + after);
        host.use_devices(4, audio_dir::OUTPUT, 0, &[1]);
        let stuck = client();
        stuck.turns.store(1, Ordering::Relaxed);
        assert_eq!(look(&mut stalls, Duration::ZERO), []);
        host.use_devices(4, audio_dir::OUTPUT, 0, &[2]);
        let moved = client();
        assert!(!Arc::ptr_eq(&stuck, &moved) && Arc::ptr_eq(&stuck.slot, &moved.slot));
        moved.turns.store(6, Ordering::Relaxed);
        assert_eq!(look(&mut stalls, STALLED), [(4, STALLED)], "the next device's calls do not hide it");
        stuck.turns.store(2, Ordering::Relaxed);
        assert_eq!(look(&mut stalls, STALLED), []);
        assert_eq!(stalls.0.len(), 1, "only the client in use is watched");
        drop(host.session_closed(4));
        assert_eq!(look(&mut stalls, STALLED), []);
        assert!(stalls.0.is_empty());

        // Closed sessions that never had audio do not pile up at a watch with nothing to follow.
        let host = Arc::new(Host::new(|| ()));
        let watched = host.clone();
        thread::spawn(move || watched.watch_stalls(|_, _| ()));
        drop(host.session_closed(5));
        wait_until("the watch takes the close", || host.requests.lock().unwrap().closed.is_empty());
    }

    #[test]
    fn silent_output_block_clock_is_exact_and_skips_long_stalls() {
        let blocks = |n: u64| n * USB_PERIOD_FRAMES as u64;
        let mut clock = BlockClock::new(7_000, SILENT_RATE, USB_PERIOD_FRAMES);
        assert_eq!(clock.due(0, 7_000), 7_000, "the first block is due at once");
        assert_eq!(clock.due(blocks(1), 7_000), 7_000 + 5_333_333);
        // Counted from the frame total: 375 blocks are 2 s and an hour of frames is an hour.
        assert_eq!(clock.due(blocks(375), 7_000), 7_000 + 2_000_000_000);
        assert_eq!(clock.due(48_000 * 3600, 7_000), 7_000 + 3_600_000_000_000);
        // A few blocks late: each keeps its time, so the late ones render at once and catch up.
        let late = 7_000 + 5 * 5_333_334;
        assert_eq!(clock.due(blocks(2), late), 7_000 + 10_666_666);
        assert_eq!(clock.due(blocks(3), late), 7_000 + 16_000_000);
        // A stall of many blocks restarts the schedule at now instead of a burst.
        let stalled = 7_000 + 1_000_000_000;
        assert_eq!(clock.due(blocks(4), stalled), stalled);
        assert_eq!(clock.due(blocks(5), stalled), stalled + 5_333_333);
    }

    #[test]
    fn silent_output_runs_callbacks_on_the_clock_and_hands_off_to_usb() {
        /// A block of `USB_PERIOD_FRAMES` at 48 kHz, rounded down.
        const BLOCK_NS: u64 = 5_333_333;
        struct ClockCtx {
            epoch: Instant,
            silent_blocks: AtomicUsize,
            usb_blocks: AtomicUsize,
            prev_host_time: AtomicU64,
            prev_sample_time: AtomicU64,
            /// A silent block started before its time, came less than a block after the one
            /// before it, skipped frames, or had another format.
            wrong: AtomicBool,
        }
        extern "C" fn tick(ctx: *mut c_void, block: *mut AudioBlock) {
            let ctx = unsafe { &*(ctx as *const ClockCtx) };
            let b = unsafe { &*block };
            if b.device != SILENT_OUTPUT_ID {
                ctx.usb_blocks.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let format = (b.sample_rate, b.frames as usize, b.channels, b.has_time);
            let mut wrong = format != (f64::from(SILENT_RATE), USB_PERIOD_FRAMES, u32::from(SILENT_CHANNELS), 1)
                || b.host_time > mock_clock_ns(ctx.epoch);
            let prev_host_time = ctx.prev_host_time.swap(b.host_time, Ordering::Relaxed);
            let prev_sample_time = ctx.prev_sample_time.swap(b.sample_time as u64, Ordering::Relaxed);
            // A new stream starts its sample time at zero.
            if b.sample_time != 0.0 {
                wrong |= b.sample_time as u64 != prev_sample_time + USB_PERIOD_FRAMES as u64
                    || b.host_time < prev_host_time + BLOCK_NS;
            }
            ctx.wrong.fetch_or(wrong, Ordering::Relaxed);
            ctx.silent_blocks.fetch_add(1, Ordering::Relaxed);
        }

        let backend = MockUsbBackend::new();
        let host = Arc::new(Host::new(|| {}));
        let mut usb = UsbAudioManager::new(backend.clone(), 5_000_000);
        let publish = |usb: &UsbAudioManager| {
            host.publish(
                #[cfg(feature = "pci-hda")]
                &[],
                usb,
            )
        };
        let routes = || host.requests.lock().unwrap().routes();
        usb.refresh();
        publish(&usb);
        assert_eq!(host.list_devices(), [silent_output(true)], "no hardware: the silent output is the default");

        let ctx = Box::new(ClockCtx {
            epoch: backend.epoch,
            silent_blocks: AtomicUsize::new(0),
            usb_blocks: AtomicUsize::new(0),
            prev_host_time: AtomicU64::new(0),
            prev_sample_time: AtomicU64::new(0),
            wrong: AtomicBool::new(false),
        });
        let entry = unsafe { AudioEntry::from_cmd(tick as *const () as u64, (&*ctx as *const ClockCtx) as u64) };
        host.set_entry(30, audio_dir::OUTPUT, 0, entry).finish();
        host.use_devices(30, audio_dir::OUTPUT, 0, &[SILENT_OUTPUT_ID]);
        let selected = Instant::now();
        assert!(!usb.reconcile(&routes(), &host));
        assert!(usb.silent.stream.is_some(), "the selected silent output runs");
        wait_until("silent blocks", || ctx.silent_blocks.load(Ordering::Relaxed) >= 24);
        assert!(selected.elapsed() >= Duration::from_nanos(23 * BLOCK_NS), "never faster than real time");

        // A DAC arrives and becomes the default; the app follows it, and the silent stream
        // stops before the DAC's opens.
        backend.set_devices(vec![usb_info(3, USB_AUDIO_DIR_PLAYBACK, 2, 0, rate_bit(48_000), b"usb-audio 1209:0003")]);
        assert!(usb.refresh());
        publish(&usb);
        let dac = usb_audio_device_id(3, audio_dir::OUTPUT);
        let list = host.list_devices();
        assert_eq!((list.len(), list[0].id, list[0].is_default), (2, dac, true));
        assert_eq!(list[1], silent_output(false));
        host.use_devices(30, audio_dir::OUTPUT, 0, &[dac]);
        usb.reconcile(&routes(), &host);
        assert!(usb.silent.stream.is_none(), "the silent stream stopped for the DAC");
        let silent_blocks = ctx.silent_blocks.load(Ordering::Relaxed);
        wait_until("the DAC plays the callback", || {
            ctx.usb_blocks.load(Ordering::Relaxed) >= 4 && !backend.playback_samples(3).is_empty()
        });
        assert_eq!(ctx.silent_blocks.load(Ordering::Relaxed), silent_blocks, "no silent block after the handoff");

        // Unplugged: the silent output is the default again and takes the callback back.
        backend.disconnect_device(3);
        assert!(usb.refresh());
        publish(&usb);
        assert_eq!(host.list_devices(), [silent_output(true)]);
        host.use_devices(30, audio_dir::OUTPUT, 0, &[SILENT_OUTPUT_ID]);
        usb.reconcile(&routes(), &host);
        wait_until("the silent output resumed", || ctx.silent_blocks.load(Ordering::Relaxed) >= silent_blocks + 3);

        // The session gone: its callback is retired and nothing keeps the silent stream running.
        host.session_closed(30);
        let after_close = ctx.silent_blocks.load(Ordering::Relaxed);
        usb.reconcile(&routes(), &host);
        assert!(usb.silent.stream.is_none(), "no output selected: the silent stream stopped");
        assert_eq!(ctx.silent_blocks.load(Ordering::Relaxed), after_close, "zero callbacks after session_closed");
        assert!(!ctx.wrong.load(Ordering::Relaxed), "every silent block came on time, in order, as 48 kHz stereo");
        usb.shutdown();
        assert_eq!(backend.open_stream_count(), 0);
    }
}
