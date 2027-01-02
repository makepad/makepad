//! The MicroDuck's ears: a driver that says `Listen` hears what the robot's own microphones hear, as `Mic16k`.
//! rk3566.rk3566-audio has the hardware.
//!
//! Two parts that never wait for each other:
//!
//! - [`on_irq`], the PDM receiver's interrupt on the boot core, moves 64 frames every 4 ms from the FIFO into a ring
//!   of 256 ms, and wakes the Wi-Fi thread once 20 ms are there.
//! - [`LiveMic`] on that thread opens the microphones, takes the sound out of the ring and closes them again.
//!
//! The microphones are only open while somebody listens. Should the Wi-Fi thread be away, so that the ring fills up, the
//! interrupt closes them itself, and the thread's next look for sound opens them again.
//!
//! Before that a thread hears for a second whether the sound comes as it should, and ends. The driver is offered no
//! microphone that did not pass: at a wrong rate it would hear a wrong pitch.
//!
//! The interrupt takes the receiver with one `try_lock`. Whoever opens or closes it holds it for the few register
//! accesses of that, and an interrupt that comes just then returns and is raised again.
#![forbid(unsafe_code)]

use super::{cru::GPLL_HZ, face_reflex_task, irq_line::{PDM, SDMMC1}, live_speaker::LiveSpeaker, speaker_check::AudioIo, PhysMmio, AUDIO_BARRED};
use crate::arch::arm64::{irq, sched_arm64, timer, Arm64};
use core::{fmt, ptr, sync::atomic::{AtomicBool, Ordering}};
use makepad_os_core::{lockdep::rank, sync::RankedIrqSpinLock};
use makepad_os_rk3399_soc::mmio::MmioSpace;
use microduck_runtime::AudioStream;
use rk3566_audio::{clock::enable_pdm, AudioError, CaptureRate, Consumer, MicStats, MonoMix, PcmRing, PdmConfig, PdmController, Producer, FRAME_SAMPLES, LINK_RATE_HZ};

/// 256 ms at 16 kHz.
const RING: usize = 4096;
/// Half of the FIFO. The other half is the interrupt's time: 4 ms.
const INTERRUPT_FRAMES: u8 = 64;
const MS: u64 = 1_000_000;
/// The microphones' start, as `speaker_check` has it.
const SETTLE_NS: u64 = 400 * MS;
const CHECK_NS: u64 = 1_000 * MS;
/// How far the rate may be off in the check, in percent.
const TOLERANCE: u64 = 5;

/// What the interrupt works with.
struct Capture<M: MmioSpace> {
    pdm: PdmController<AudioIo<M>>,
    recorded: Producer<'static, RING>,
    /// During the check, which needs nothing in the ring.
    stats: Option<MicStats>,
    fault: Option<AudioError>,
}

/// What the parts share.
pub struct Live<M: MmioSpace> {
    ring: PcmRing<RING>,
    /// Once the check has set it up.
    capture: RankedIrqSpinLock<Option<Capture<M>>, Arm64, { rank::IRQ_DEV }>,
    /// The receiver runs. Written with `capture` locked.
    is_open: AtomicBool,
    /// The check went well, and there was no fault since.
    ready: AtomicBool,
}

/// The kernel around the microphones.
pub trait Host {
    fn now_ns(&self) -> u64;
    /// Sleeps for `ns`, or less.
    fn sleep(&self, ns: u64);
    /// The receiver's line.
    fn mask(&self);
    fn unmask(&self);
}

impl<M: MmioSpace + Copy> Live<M> {
    pub const fn new() -> Self { Self { ring: PcmRing::new(), capture: RankedIrqSpinLock::new(None), is_open: AtomicBool::new(false), ready: AtomicBool::new(false) } }

    /// The top half. When it returns, the line is low or masked, or somebody has the receiver for the moment. True if
    /// the Wi-Fi thread has something to look at.
    pub fn interrupt(&self, mask: impl FnOnce()) -> bool {
        let Some(mut slot) = self.capture.try_lock_untracked() else { return false };
        let Some(capture) = slot.as_mut().filter(|_| self.is_open()) else {
            mask();
            return false;
        };
        let served = match &mut capture.stats {
            Some(stats) => capture.pdm.measure_irq(stats),
            None => capture.pdm.service_irq(&mut capture.recorded),
        };
        if let Err(e) = served {
            capture.fault = Some(e);
            self.ready.store(false, Ordering::Release);
        } else if capture.recorded.free() != 0 {
            return capture.recorded.len() >= FRAME_SAMPLES;
        }
        mask();
        self.is_open.store(false, Ordering::Release);
        // If that fails too, the line is masked and the block's interrupts are off.
        let _ = capture.pdm.stop();
        true
    }

    fn is_open(&self) -> bool { self.is_open.load(Ordering::Acquire) }

    pub fn has_mic(&self) -> bool { self.ready.load(Ordering::Acquire) }

    /// Starts the receiver, if it does not run.
    fn open(&self, host: &impl Host) -> Result<(), AudioError> {
        let mut slot = self.capture.lock();
        let Some(capture) = slot.as_mut().filter(|_| !self.is_open()) else { return Ok(()) };
        capture.pdm.start()?;
        self.is_open.store(true, Ordering::Release);
        host.unmask();
        Ok(())
    }

    /// Stops the receiver and the microphones' clock. `None` if it did not run.
    pub fn close(&self, host: &impl Host) -> Option<Result<(), AudioError>> {
        let mut slot = self.capture.lock();
        let capture = slot.as_mut().filter(|_| self.is_open())?;
        host.mask();
        self.is_open.store(false, Ordering::Release);
        Some(capture.pdm.stop())
    }

    /// Hears for a second whether the sound comes as it should. The receiver is off afterwards. Once for each `Live`.
    pub fn check(&'static self, io: M, host: &impl Host) -> Option<Check> {
        let recorded = self.ring.producer()?;
        let io = AudioIo(io);
        let mclk_hz = enable_pdm(&io, GPLL_HZ);
        let pdm = PdmController::new(io, PdmConfig { mclk_hz, rate: CaptureRate::Hz16000, mix: MonoMix::Average, interrupt_frames: INTERRUPT_FRAMES });
        *self.capture.lock() = Some(Capture { pdm, recorded, stats: Some(MicStats::new()), fault: None });
        let started = self.open(host);
        let (mut start_ns, mut overruns) = (host.now_ns(), 0);
        if started.is_ok() {
            rest(host, SETTLE_NS);
            start_ns = host.now_ns();
            if let Some(capture) = self.capture.lock().as_mut() { (capture.stats, overruns) = (Some(MicStats::new()), capture.pdm.overruns()); }
            rest(host, CHECK_NS);
        }
        let took_us = host.now_ns().saturating_sub(start_ns) / 1000;
        let stopped = self.close(host).unwrap_or(Ok(()));
        let (stats, fault, overruns) = {
            let mut slot = self.capture.lock();
            let capture = slot.as_mut()?;
            (capture.stats.take()?, capture.fault.take(), capture.pdm.overruns().wrapping_sub(overruns))
        };
        let check = Check { stats, overruns, took_us, mclk_hz, heard: started.and(fault.map_or(Ok(()), Err)).and(stopped) };
        self.ready.store(check.is_sound(), Ordering::Release);
        Some(check)
    }
}

fn rest(host: &impl Host, ns: u64) {
    let end = host.now_ns() + ns;
    loop {
        let left = end.saturating_sub(host.now_ns());
        if left == 0 { return; }
        host.sleep(left);
    }
}

/// What the microphones gave in a second.
pub struct Check {
    stats: MicStats,
    overruns: u32,
    took_us: u64,
    mclk_hz: u32,
    heard: Result<(), AudioError>,
}

impl Check {
    pub fn is_sound(&self) -> bool {
        let due = self.took_us * u64::from(LINK_RATE_HZ) / 1_000_000;
        self.heard.is_ok() && due != 0 && u64::from(self.stats.frames()).abs_diff(due) * 100 <= due * TOLERANCE
    }
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mic 1s: frames={} overruns={} {} in {} us, mclk={} Hz, rate={LINK_RATE_HZ} Hz", self.stats.frames(), self.overruns, self.stats, self.took_us, self.mclk_hz)?;
        if let Err(e) = &self.heard { write!(f, " failed: {e:?}")?; }
        Ok(())
    }
}

/// The Wi-Fi thread's end. Nothing here waits.
pub struct LiveMic<M: MmioSpace + 'static = PhysMmio, H = Kernel> {
    /// `None` for a boot without the microphones.
    sound: Option<(&'static Live<M>, Consumer<'static, RING>)>,
    host: H,
    listens: bool,
}

impl<M: MmioSpace + Copy, H: Host> LiveMic<M, H> {
    pub fn absent(host: H) -> Self { Self { sound: None, host, listens: false } }

    /// There is one for each `live`.
    pub fn new(live: &'static Live<M>, host: H) -> Self { Self { sound: live.ring.consumer().map(|heard| (live, heard)), host, listens: false } }

    pub fn has_mic(&self) -> bool { self.sound.as_ref().is_some_and(|(live, _)| live.has_mic()) }

    pub fn set_listening(&mut self, on: bool) {
        let Some((live, heard)) = &mut self.sound else { return };
        if on == self.listens || on && !live.has_mic() { return; }
        self.listens = on;
        if on {
            heard.skip_to_latest(0);
            if let Err(e) = live.open(&self.host) { return self.give_up(Some(e)); }
            kprintln!("[microduck] microphone: open, somebody listens");
        } else {
            let closed = live.close(&self.host);
            heard.skip_to_latest(0);
            kprintln!("[microduck] microphone: closed {:?}, lost={}", closed, heard.lost());
        }
    }

    pub fn discard(&mut self) {
        if let Some((_, heard)) = &mut self.sound { heard.skip_to_latest(0); }
    }

    pub fn read(&mut self, out: &mut [i16; FRAME_SAMPLES]) -> bool {
        let Some((live, heard)) = self.sound.as_mut().filter(|_| self.listens) else { return false };
        if live.is_open() {
            let is_read = heard.read_exact(FRAME_SAMPLES, |i, sample| out[i] = sample);
            if is_read { face_reflex_task::hear(out); }
            return is_read;
        }
        // It went off by itself, or for an image that was not written after all. What is queued is old.
        heard.skip_to_latest(0);
        if !live.has_mic() {
            let fault = live.capture.lock().as_mut().and_then(|capture| capture.fault.take());
            self.give_up(fault);
        } else if let Err(e) = live.open(&self.host) {
            self.give_up(Some(e));
        }
        false
    }

    /// No microphone for the rest of this boot.
    fn give_up(&mut self, why: Option<AudioError>) {
        self.listens = false;
        if let Some((live, _)) = &self.sound { live.ready.store(false, Ordering::Release); }
        kprintln!("[microduck] MICROPHONE FAULT: {:?}: none for the rest of this boot", why);
    }
}

/// The robot's voice and its ears, for whoever drives it over Wi-Fi.
pub struct LiveAudio<M: MmioSpace + 'static = PhysMmio, H = Kernel> {
    pub speaker: LiveSpeaker<M>,
    pub mic: LiveMic<M, H>,
}

impl LiveAudio {
    pub fn absent() -> Self { Self { speaker: LiveSpeaker::absent(), mic: LiveMic::absent(Kernel) } }
}

impl<M: MmioSpace + Copy, H: Host> AudioStream for LiveAudio<M, H> {
    fn read_mic(&mut self, out: &mut [i16; FRAME_SAMPLES]) -> bool { self.mic.read(out) }
    fn discard_mic(&mut self) { self.mic.discard(); }
    fn has_mic(&self) -> bool { self.mic.has_mic() }
    fn set_listening(&mut self, on: bool) { self.mic.set_listening(on); }
    fn has_speaker(&self) -> bool { self.speaker.has_speaker() }
    fn play(&mut self, samples: &[i16]) -> usize { self.speaker.play(samples) }
    fn hush_speaker(&mut self) { self.speaker.hush_speaker(); }
}

// ---- The robot's ----

static LIVE: Live<PhysMmio> = Live::new();

pub struct Kernel;

impl Host for Kernel {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn sleep(&self, ns: u64) { PDM.sleep(ns); }
    fn mask(&self) { irq::mask_line(PDM.intid()); }
    fn unmask(&self) { irq::unmask_line(PDM.intid()); }
}

/// The PDM receiver's interrupt, on the boot core.
pub fn on_irq() {
    if LIVE.interrupt(|| irq::mask_line(PDM.intid())) { SDMMC1.wake(); }
}

/// Starts the check on `core` and returns the end that hears. The robot has a microphone once that went well. Not
/// after a fault of the speaker's check, which is over by now: then nothing here is touched.
pub fn start(core: Option<usize>) -> LiveMic {
    if AUDIO_BARRED.load(Ordering::Relaxed) {
        kprintln!("[microduck] microphone: left off after the speaker's fault");
        return LiveMic::absent(Kernel);
    }
    if sched_arm64::spawn_kernel_thread(check_main, ptr::null_mut(), core).is_none() {
        kprintln!("[microduck] no microphone: no thread");
        return LiveMic::absent(Kernel);
    }
    LiveMic::new(&LIVE, Kernel)
}

extern "C" fn check_main(_: *mut u8) {
    let Some(check) = LIVE.check(PhysMmio(()), &Kernel) else { return };
    kprintln!("[microduck] {}", check);
    kprintln!("[microduck] microphone: {}", if check.is_sound() { "ready, off until somebody listens" } else { "NOT OFFERED, it is not as it should be" });
}

/// Closes the microphones ahead of `what`. Only for the thread that has the [`LiveMic`], which opens them again at its
/// next look for sound if somebody still listens.
pub fn stop_for(what: &str) {
    if let Some(closed) = LIVE.close(&Kernel) { kprintln!("[microduck] microphone: closed for {}: {:?}", what, closed); }
}
