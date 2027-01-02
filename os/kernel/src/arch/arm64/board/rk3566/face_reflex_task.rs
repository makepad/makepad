//! The MicroDuck's own eyes: a thread that finds faces in the camera's pictures and sees whose lips move with the sound.
//! `microduck_runtime::face_reflex` has the logic, and the motion core turns the head.
//!
//! - [`offer`], for whoever has the camera's pictures, and [`hear`], for whoever has the microphones. Neither waits, and
//!   both cost next to nothing while this thread does not want a picture.
//! - [`start`], for whoever starts the motion core, with the eyes of its end of the bridge.
//! - [`submit_model`] and [`model_outcome`], for whoever got a network over the air. Neither waits: this thread reads it.
//!
//! The network is an UltraFace RFB-320 in ONNX, and no part of the image: [`MODEL_PATH`] on slot A, or what
//! [`submit_model`] brings, which also takes the place of one in use and is gone with the boot. Without either, or with
//! a file that is not sound, the thread waits. The duck then does everything else, and refuses a `WakeScan`.
#![forbid(unsafe_code)]

use super::{duck_runtime::sleep, emmc_log::{Fault, Reason}, headless, service_core, wdog::Armed, wifi_ota::{InstallOutcome, ModelSlot, MODEL_ROOM}, RT_CORE};
use super::super::super::{sched_arm64, timer, Arm64};
use alloc::{string::String, vec::Vec};
use core::{fmt, ptr, sync::atomic::{AtomicBool, AtomicU32, Ordering}};
use makepad_os_core::{lockdep::rank, sync::RankedIrqSpinLock};
use microduck_runtime::{Eyes, FrameTap, MicTap, Network, Nv12, Watcher};

pub const MODEL_PATH: &str = "/boot/ultraface.onnx";
const MS: u64 = 1_000_000;
/// After this many pictures the log gets their mean time.
const TIMED: u32 = 100;
/// Even a network that is too slow leaves the core's other threads this much after each picture.
const PAUSE_NS: u64 = 5 * MS;

static FRAMES: FrameTap = FrameTap::new();
static SOUND: MicTap = MicTap::new();
/// Goes up with each picture and each network that came over the air. The thread sleeps on it.
static OFFERED: AtomicU32 = AtomicU32::new(0);
/// What `start` hands to its thread.
static JOB: RankedIrqSpinLock<Option<(Eyes<'static>, Armed)>, Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);
/// A network's file that came over the air. Held only to move it in or out, and for what became of it.
static NEXT: RankedIrqSpinLock<ModelSlot, Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(ModelSlot::new());
/// The thread is there to take one.
static LOOKS: AtomicBool = AtomicBool::new(false);

/// A picture that was taken at `at_ns`, of the monotonic clock. Copies it if the thread is waiting for one. It should lie
/// in cached memory.
pub fn offer(at_ns: u64, picture: &Nv12) {
    if FRAMES.offer((at_ns / MS) as u32, picture) { wake(); }
}

fn wake() {
    OFFERED.fetch_add(1, Ordering::Release);
    sched_arm64::futex_wake(OFFERED.as_ptr(), 1);
}

/// What the microphones have just heard, 16,000 samples a second.
pub fn hear(samples: &[i16]) { SOUND.hear(samples); }

/// Hands the thread the network in `bytes`, an ONNX file, to look with. False if it is not there, or has not settled the
/// one before. A file that is not sound changes nothing, which [`model_outcome`] tells.
pub fn submit_model(session_id: u32, bytes: Vec<u8>) -> bool {
    if bytes.len() > MODEL_ROOM || !LOOKS.load(Ordering::Acquire) { return false; }
    let offered = NEXT.lock().offer(session_id, bytes);
    // One that comes back is freed here, when the lock is free again.
    let is_taken = offered.is_ok();
    if is_taken { wake(); }
    is_taken
}

/// What became of the model that [`submit_model`] had from that session.
pub fn model_outcome(session_id: u32) -> InstallOutcome { NEXT.lock().outcome(session_id) }

/// Why there is no network from the card.
enum NoEyes {
    Memory,
    NoModel(Fault),
    Unsound(String),
}

impl fmt::Display for NoEyes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str("no memory"),
            Self::NoModel(e) => write!(f, "no model {MODEL_PATH}: {e:?}"),
            Self::Unsound(e) => write!(f, "{MODEL_PATH} refused: {e}"),
        }
    }
}

/// Starts the thread, once. It reads the network from the card first, so nobody waits for that. Never on the servo
/// loop's core or the boot core: a picture may take it a long time.
pub fn start(eyes: Eyes<'static>, armed: Armed) {
    let Some(core) = service_core().filter(|core| *core > RT_CORE) else { return kprintln!("[face] off: no core to spare") };
    *JOB.lock() = Some((eyes, armed));
    LOOKS.store(true, Ordering::Release);
    if sched_arm64::spawn_kernel_thread(face_main, ptr::null_mut(), Some(core)).is_none() {
        LOOKS.store(false, Ordering::Release);
        kprintln!("[face] off: no thread");
    }
}

extern "C" fn face_main(_: *mut u8) {
    let Some((mut eyes, armed)) = JOB.lock().take() else { return };
    // With the length of its file, if it came over the air.
    let (mut network, mut from_air) = match read_network(armed) {
        Ok(network) => (network, None),
        Err(e) => {
            kprintln!("[face] waiting for model: {}", e);
            headless::flush_boot_log(Reason::Progress);
            next_network()
        }
    };
    loop {
        // Only now it wants pictures: without a network they would be copied for nothing.
        eyes = match Watcher::new(network, eyes, &FRAMES, &SOUND) {
            Ok(watcher) => {
                if let Some(len) = from_air { settle(Ok(len)); }
                watch(watcher)
            }
            Err(eyes) => eyes,
        };
        match from_air {
            Some(_) => settle(Err("no memory")),
            None => {
                kprintln!("[face] waiting for model: no memory");
                headless::flush_boot_log(Reason::Progress);
            }
        }
        (network, from_air) = next_network();
    }
}

/// Tells what became of the network that came over the air last: the length of its file, or why it is not in use.
#[inline(never)]
fn settle(installed: Result<usize, &str>) {
    match installed {
        Ok(len) => kprintln!("[face] ota model active bytes={}", len),
        Err(why) => kprintln!("[face] ota model refused: {}", why),
    }
    NEXT.lock().settle(installed.is_ok());
    headless::flush_boot_log(Reason::Progress);
}

/// The network that came over the air, if one did, with the length of its file. One that is not sound is settled here.
#[inline(never)]
fn take_network() -> Option<(Network, usize)> {
    let bytes = NEXT.lock().take()?;
    match Network::read(&bytes) {
        Ok(network) => Some((network, bytes.len())),
        Err(e) => {
            settle(Err(&e));
            None
        }
    }
}

/// Sleeps until a sound network comes over the air.
#[inline(never)]
fn next_network() -> (Network, Option<usize>) {
    loop {
        // Read first, so that one that comes between the look and the sleep ends the sleep at once.
        let offered = OFFERED.load(Ordering::Acquire);
        if let Some((network, len)) = take_network() { return (network, Some(len)); }
        sched_arm64::futex_wait(OFFERED.as_ptr(), offered, i64::MAX);
    }
}

#[inline(never)]
fn read_network(armed: Armed) -> Result<Network, NoEyes> {
    let start_ns = timer::monotonic_ns();
    let mut file = Vec::new();
    file.try_reserve_exact(MODEL_ROOM).map_err(|_| NoEyes::Memory)?;
    file.resize(MODEL_ROOM, 0);
    let len = headless::slot_a_read_file(armed, MODEL_PATH, &mut file).map_err(NoEyes::NoModel)?;
    let network = Network::read(&file[..len]).map_err(NoEyes::Unsound)?;
    kprintln!("[face] ready: model of {} bytes in {} ms", len, timer::monotonic_ns().saturating_sub(start_ns) / MS);
    Ok(network)
}

#[inline(never)]
fn watch(mut watcher: Watcher<'static, Network>) -> ! {
    let (mut pictures, mut spent_ns) = (0u32, 0);
    loop {
        // Read first, so that a picture or a network that comes between the look and the sleep ends the sleep at once.
        let offered = OFFERED.load(Ordering::Acquire);
        if let Some((network, len)) = take_network() {
            // The one before is freed here, on this thread.
            watcher.look_with(network);
            settle(Ok(len));
            (pictures, spent_ns) = (0, 0);
        }
        let start_ns = timer::monotonic_ns();
        let Some(seen) = watcher.look() else {
            sched_arm64::futex_wait(OFFERED.as_ptr(), offered, i64::MAX);
            continue;
        };
        if pictures < TIMED {
            (pictures, spent_ns) = (pictures + 1, spent_ns + timer::monotonic_ns().saturating_sub(start_ns));
            if pictures == 1 || pictures == TIMED { kprintln!("[face] pictures={} mean_us={} faces={}", pictures, spent_ns / u64::from(pictures) / 1000, seen.faces().len()); }
        }
        sleep(PAUSE_NS);
    }
}
