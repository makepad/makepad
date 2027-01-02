//! The MicroDuck's voice: what the driver sends as `Speaker24k` comes out of the robot's own speaker.
//! rk3566.rk3566-audio has the hardware and its order.
//!
//! Three parts that never wait for each other:
//!
//! - [`LiveSpeaker`] on the Wi-Fi thread puts samples into a ring of 512 ms.
//! - [`on_irq`], I2S1's interrupt on the boot core, moves them on into the FIFO, 16 frames every 0.33 ms. It
//!   wakes nobody, unless something is wrong.
//! - [`Lifecycle`], a thread that sleeps until there is something to say. It turns the codec and the amplifier on
//!   while the interrupt sends silence and the speech waits in the ring, and off again after 3 s without any.
//!
//! The interrupt takes the transmitter with one `try_lock`. The thread holds it for a few instructions at a time,
//! and an interrupt that comes just then returns and is raised again. Nobody ever spins in it.
//!
//! The codec is in the chip that supplies the CPU and the DRAM. All access goes through [`CodecOnlyI2c`], and the
//! supplies' registers are compared before and after each time the speaker was on. A change, or a codec that does
//! not go off, ends the sound for this boot. The driver then hears that there is no speaker.
#![forbid(unsafe_code)]

use super::{cru::{Block, Cru, GPLL_HZ}, gpio::Bank, irq_line::I2S1, speaker_check::{self, AudioIo, CodecOnlyI2c, Fault, Supplies, SUPPLIES}, PhysMmio};
use crate::arch::arm64::{irq, sched_arm64, timer, Arm64};
use core::{fmt, mem, ptr, sync::atomic::{fence, AtomicBool, AtomicU32, Ordering}};
use makepad_os_core::{lockdep::rank, sync::RankedIrqSpinLock};
use makepad_os_rk3399_soc::mmio::MmioSpace;
use microduck_runtime::AudioStream;
use rk3566_audio::{clock::enable_i2s1, speaker::DEFAULT_PREBUFFER, AmpPolarity, Amplifier, AudioError, CodecRoutingProfile, DacGain, HeadphoneBoost, I2sController, PcmRing, Producer,
    Rk809CodecGuard, SpeakerPath, FRAME_SAMPLES};

/// 512 ms at 16 kHz. The driver keeps 120 ms ahead, and the start takes a little over 100 ms.
const RING: usize = 8192;
const MS: u64 = 1_000_000;
/// For the codec's output to come to rest ahead of the amplifier, and from that one's start to the first sound.
/// Margins as in `SpeakerOutput`, not figures of a datasheet.
const SETTLE_NS: u64 = 50 * MS;
/// For the fade, which takes 5.3 ms, and for the amplifier to close ahead of the codec.
const CLOSE_NS: u64 = 15 * MS;
/// Between two looks at a speaker that is on, and how long it stays on without speech.
const LOOK_NS: u64 = 500 * MS;
const REST_NS: u64 = 3_000 * MS;
/// The frames of [`SETTLE_NS`], halved: a transmitter that sends fewer stands still.
const LEAST_SETTLED: u32 = 1_200;
/// After a fault that left everything off in order. So many in a row end the sound for this boot.
const RETRY_NS: u64 = 1_000 * MS;
const TRIES: u32 = 3;
/// For a stop ahead of a reset. It takes under 100 ms.
const STOP_NS: u64 = 500 * MS;

/// The face board's amplifier. A trial boot of `speaker_check` measured it on the robot: its microphones heard the
/// chime with the pad high and not with it low, and none of the supplies' registers had changed.
const AMP: AmpPolarity = AmpPolarity::ActiveHigh;

/// The stock system's level, together with the loudest [`DacGain`].
const BOOST: HeadphoneBoost = HeadphoneBoost::Db9;

/// What the interrupt works with.
struct Feed<M: MmioSpace> {
    i2s: I2sController<AudioIo<M>>,
    path: SpeakerPath<'static, RING>,
    is_on: bool,
    /// Frames handed to the transmitter, wrapping.
    sent: u32,
    /// There was speech since the thread's last look.
    spoke: bool,
    /// Why the interrupt gave up. The line is masked since.
    fault: Option<AudioError>,
}

/// What the three parts share.
pub struct Live<M: MmioSpace> {
    ring: PcmRing<RING>,
    sounding: AtomicBool,
    /// Once the thread has set it up.
    feed: RankedIrqSpinLock<Option<Feed<M>>, Arm64, { rank::IRQ_DEV }>,
    /// The chip on the bus is the right one, and nothing has barred the sound.
    ready: AtomicBool,
    /// 1: everything is off, and stays so until the thread is woken. A futex word, for [`stop_for`].
    resting: AtomicU32,
    /// Go off now. The next samples end it.
    stop: AtomicBool,
}

impl<M: MmioSpace + Copy> Live<M> {
    pub const fn new() -> Self {
        Self { ring: PcmRing::new(), sounding: AtomicBool::new(false), feed: RankedIrqSpinLock::new(None), ready: AtomicBool::new(false), resting: AtomicU32::new(1), stop: AtomicBool::new(false) }
    }

    /// The top half. When it returns, the line is low or masked, or the thread has the transmitter for the moment.
    /// True if the thread has to be woken.
    pub fn interrupt(&self, mask: impl FnOnce()) -> bool {
        let Some(mut slot) = self.feed.try_lock_untracked() else { return false };
        let Some(feed) = slot.as_mut().filter(|feed| feed.is_on) else {
            mask();
            return false;
        };
        match feed.i2s.service_irq(&mut feed.path) {
            Ok(sent) => {
                feed.sent = feed.sent.wrapping_add(sent as u32);
                feed.spoke |= !feed.path.is_finished();
                false
            }
            Err(e) => {
                feed.fault = Some(e);
                mask();
                true
            }
        }
    }

    /// For the thread, which has set it up.
    fn feed<R>(&self, work: impl FnOnce(&mut Feed<M>) -> R) -> R { work(self.feed.lock().as_mut().expect("the speaker's thread has set it up")) }

    pub fn has_speaker(&self) -> bool { self.ready.load(Ordering::Acquire) }

    /// Asks for silence, and returns whether everything is off already.
    pub fn stop(&self) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        // Either this sees that the thread has begun, or the thread sees the stop before it turns anything on.
        fence(Ordering::SeqCst);
        self.resting.load(Ordering::Acquire) != 0
    }
}

/// The Wi-Fi thread's end. Nothing here waits.
pub struct LiveSpeaker<M: MmioSpace + 'static = PhysMmio> {
    /// `None` for a boot without the sound.
    speech: Option<(&'static Live<M>, Producer<'static, RING>)>,
    wake: fn(),
}

impl<M: MmioSpace + Copy> LiveSpeaker<M> {
    pub fn absent() -> Self { Self { speech: None, wake: || {} } }

    /// There is one for each `live`.
    pub fn new(live: &'static Live<M>, wake: fn()) -> Self { Self { speech: live.ring.producer().map(|speech| (live, speech)), wake } }
}

impl<M: MmioSpace + Copy> AudioStream for LiveSpeaker<M> {
    fn read_mic(&mut self, _: &mut [i16; FRAME_SAMPLES]) -> bool { false }
    fn discard_mic(&mut self) {}
    fn has_speaker(&self) -> bool { self.speech.as_ref().is_some_and(|(live, _)| live.has_speaker()) }

    fn play(&mut self, samples: &[i16]) -> usize {
        let Some((live, speech)) = self.speech.as_mut().filter(|(live, _)| live.has_speaker()) else { return 0 };
        live.stop.store(false, Ordering::Relaxed);
        let taken = speech.push(samples.iter().copied());
        // Either the thread finds the samples before it sleeps, or this finds that it rests.
        fence(Ordering::SeqCst);
        if live.resting.load(Ordering::Relaxed) != 0 { (self.wake)(); }
        taken
    }

    /// The interrupt fades out within 5.3 ms. A speaker that is off finds the mark when it goes on.
    fn hush_speaker(&mut self) {
        if let Some((_, speech)) = &mut self.speech { speech.flush(); }
    }
}

/// The kernel around the thread.
pub trait Host {
    fn now_ns(&self) -> u64;
    /// Sleeps for `ns`, or until somebody wakes this thread.
    fn sleep(&self, ns: u64);
    /// Wakes whoever sleeps on `resting`, which has changed.
    fn wake_stopper(&self, resting: &AtomicU32);
    /// The transmitter's line.
    fn mask(&self);
    fn unmask(&self);
}

/// Why the speaker goes off ahead of its time.
enum End {
    Stopped,
    Fault(AudioError),
}

impl From<AudioError> for End {
    fn from(e: AudioError) -> Self { Self::Fault(e) }
}

/// One time that the speaker was on.
pub struct Session {
    pub played: Result<(), Fault>,
    /// The supplies' registers before and after. `None` after a failed read.
    supplies: [Option<Supplies>; 2],
    /// Whether the codec and the transmitter went off again, once they were on.
    stopped: Option<Result<(), AudioError>>,
    frames: u32,
    underruns: u32,
    ms: u64,
}

impl Session {
    pub fn is_sound(&self) -> bool { speaker_check::is_sound(&self.supplies, &self.stopped) }
}

impl fmt::Display for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "on for {} ms, frames={} underruns={} pmic_drift={:?}/{} stopped={:?}", self.ms, self.frames, self.underruns, speaker_check::drift(&self.supplies), SUPPLIES.len(), self.stopped)?;
        if let Err(e) = &self.played { write!(f, " failed: {e:?}")?; }
        Ok(())
    }
}

/// Turns the speaker on and off. It alone touches the codec and the amplifier.
pub struct Lifecycle<M: MmioSpace + Copy + 'static, H> {
    live: &'static Live<M>,
    io: M,
    host: H,
    amplifier: Amplifier<AudioIo<M>>,
    /// Faults in a row.
    failed: u32,
}

impl<M: MmioSpace + Copy, H: Host> Lifecycle<M, H> {
    /// Closes the amplifier and looks for the codec, which it only reads. From then on the robot has a speaker.
    pub fn new(live: &'static Live<M>, io: M, host: H) -> Result<Self, Fault> {
        // A bank without its clock takes no writes.
        Cru::new(io).enable(Block::Gpio(1)).and_then(|()| Bank::open(io, 1)).map_err(Fault::Pins)?;
        let amplifier = Amplifier::new(AudioIo(io), AMP);
        let mut bus = CodecOnlyI2c::open(io).map_err(Fault::Port)?;
        let found = supplies_of_codec(&mut bus);
        bus.close();
        found?;
        let mut path = SpeakerPath::new(live.ring.consumer().ok_or(Fault::Busy)?, &live.sounding, DEFAULT_PREBUFFER);
        path.hold();
        *live.feed.lock() = Some(Feed { i2s: I2sController::new(AudioIo(io)), path, is_on: false, sent: 0, spoke: false, fault: None });
        live.ready.store(true, Ordering::Release);
        Ok(Self { live, io, host, amplifier, failed: 0 })
    }

    /// Sleeps until there is speech, and says it. `None` if nothing may be played any more in this boot.
    pub fn serve(&mut self) -> Option<Session> {
        if !self.live.has_speaker() { return None; }
        self.wait_for_speech();
        let session = self.turn_on();
        // A stop has nothing to wait for from here on.
        self.live.resting.store(1, Ordering::Release);
        self.host.wake_stopper(&self.live.resting);
        self.failed = if session.played.is_ok() { 0 } else { self.failed + 1 };
        if !session.is_sound() || self.failed == TRIES {
            self.live.ready.store(false, Ordering::Release);
        } else if session.played.is_err() {
            self.rest(RETRY_NS);
            // By now that is old.
            self.live.feed(|feed| feed.path.drop_queued());
        }
        Some(session)
    }

    fn wait_for_speech(&self) {
        loop {
            self.live.resting.store(1, Ordering::Release);
            fence(Ordering::SeqCst);
            let has_speech = self.live.feed(|feed| {
                // A word right behind the stop is a new one.
                feed.path.drop_queued_if(|| self.is_stopped());
                feed.path.has_queued()
            });
            if has_speech { break; }
            self.host.sleep(u64::MAX);
        }
        self.live.resting.store(0, Ordering::Relaxed);
        // See `Live::stop`.
        fence(Ordering::SeqCst);
    }

    fn is_stopped(&self) -> bool { self.live.stop.load(Ordering::Relaxed) }

    #[inline(never)]
    fn turn_on(&mut self) -> Session {
        let start_ns = self.host.now_ns();
        let (sent, underruns) = self.live.feed(|feed| (feed.sent, feed.i2s.underruns()));
        let mut session = Session { played: Ok(()), supplies: [None; 2], stopped: None, frames: 0, underruns: 0, ms: 0 };
        if self.is_stopped() { return session; }
        let mut bus = match CodecOnlyI2c::open(self.io) {
            Ok(bus) => bus,
            Err(e) => {
                session.played = Err(Fault::Port(e));
                return session;
            }
        };
        session.played = supplies_of_codec(&mut bus).and_then(|supplies| {
            session.supplies[0] = Some(supplies);
            self.play(&mut bus, &mut session.stopped).map_err(Fault::Audio)
        });
        if session.supplies[0].is_some() { session.supplies[1] = bus.supplies().ok(); }
        bus.close();
        (session.frames, session.underruns) = self.live.feed(|feed| (feed.sent.wrapping_sub(sent), feed.i2s.underruns().wrapping_sub(underruns)));
        session.ms = self.host.now_ns().saturating_sub(start_ns) / MS;
        session
    }

    fn play(&mut self, bus: &mut CodecOnlyI2c<M>, stopped: &mut Option<Result<(), AudioError>>) -> Result<(), AudioError> {
        let mut codec = Rk809CodecGuard::new(bus);
        codec.identify()?;
        enable_i2s1(&AudioIo(self.io), GPLL_HZ)?;
        let started = self.live.feed(|feed| {
            feed.i2s.start()?;
            (feed.is_on, feed.fault) = (true, None);
            self.host.unmask();
            Ok(())
        });
        let end = match started {
            Ok(()) => self.open(&mut codec).and_then(|()| self.attend()),
            Err(e) => Err(End::Fault(e)),
        };
        *stopped = Some(self.close(&mut codec, matches!(end, Err(End::Fault(_)))));
        match end {
            Ok(()) | Err(End::Stopped) => Ok(()),
            Err(End::Fault(e)) => Err(e),
        }
    }

    /// The interrupt sends silence meanwhile, and the speech waits.
    fn open(&mut self, codec: &mut Rk809CodecGuard<&mut CodecOnlyI2c<M>>) -> Result<(), End> {
        codec.apply(CodecRoutingProfile::Headphone(BOOST))?;
        codec.unmute(DacGain::default(), &self.amplifier)?;
        let sent = self.live.feed(|feed| feed.sent);
        self.settle(SETTLE_NS)?;
        if self.live.feed(|feed| feed.sent).wrapping_sub(sent) < LEAST_SETTLED { return Err(End::Fault(AudioError::TransmitterStalled)); }
        self.amplifier.enable()?;
        self.settle(SETTLE_NS)?;
        self.live.feed(|feed| feed.path.release());
        Ok(())
    }

    /// Returns once nobody has said anything for [`REST_NS`].
    fn attend(&self) -> Result<(), End> {
        let mut quiet_ns = self.host.now_ns();
        let (mut looked_ns, mut sent) = (quiet_ns, self.live.feed(|feed| feed.sent));
        loop {
            self.host.sleep(LOOK_NS);
            self.check()?;
            let now_ns = self.host.now_ns();
            let (sent_now, spoke) = self.live.feed(|feed| (feed.sent, mem::take(&mut feed.spoke)));
            if now_ns.saturating_sub(looked_ns) >= LOOK_NS / 2 {
                if sent_now == sent { return Err(End::Fault(AudioError::TransmitterStalled)); }
                (looked_ns, sent) = (now_ns, sent_now);
            }
            if spoke { quiet_ns = now_ns; }
            if now_ns.saturating_sub(quiet_ns) >= REST_NS { return Ok(()); }
        }
    }

    /// Fades out, then the amplifier, the codec and the transmitter go off, in this order. Every step is tried, and
    /// the first error returned. Speech that comes meanwhile waits for the next start, unless this is a stop.
    fn close(&mut self, codec: &mut Rk809CodecGuard<&mut CodecOnlyI2c<M>>, is_fault: bool) -> Result<(), AudioError> {
        if !is_fault {
            self.live.feed(|feed| feed.path.hold());
            self.rest(CLOSE_NS);
        }
        self.amplifier.disable();
        self.rest(CLOSE_NS);
        let silent = codec.apply(CodecRoutingProfile::Silent);
        let halted = self.live.feed(|feed| {
            self.host.mask();
            feed.is_on = false;
            feed.path.cut();
            feed.path.hold();
            feed.path.drop_queued_if(|| self.is_stopped());
            feed.i2s.halt()
        });
        silent.and(halted)
    }

    fn check(&self) -> Result<(), End> {
        if let Some(e) = self.live.feed(|feed| feed.fault) { return Err(End::Fault(e)); }
        if self.is_stopped() { Err(End::Stopped) } else { Ok(()) }
    }

    /// [`Self::rest`] that a stop or a fault ends.
    fn settle(&self, ns: u64) -> Result<(), End> {
        let end = self.host.now_ns() + ns;
        loop {
            self.check()?;
            let left = end.saturating_sub(self.host.now_ns());
            if left == 0 { return Ok(()); }
            self.host.sleep(left);
        }
    }

    /// Sleeps for all of `ns`, whoever wakes this thread.
    fn rest(&self, ns: u64) {
        let end = self.host.now_ns() + ns;
        loop {
            let left = end.saturating_sub(self.host.now_ns());
            if left == 0 { return; }
            self.host.sleep(left);
        }
    }
}

/// Proves that the chip is an RK809, then reads what its supplies are set to.
fn supplies_of_codec<M: MmioSpace + Copy>(bus: &mut CodecOnlyI2c<M>) -> Result<Supplies, Fault> {
    Rk809CodecGuard::new(&mut *bus).identify().map_err(Fault::Chip)?;
    bus.supplies().map_err(Fault::Supplies)
}

// ---- The robot's ----

static LIVE: Live<PhysMmio> = Live::new();

struct Kernel;

impl Host for Kernel {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn sleep(&self, ns: u64) { I2S1.sleep(ns); }
    fn wake_stopper(&self, resting: &AtomicU32) { sched_arm64::futex_wake(resting.as_ptr(), 1); }
    fn mask(&self) { irq::mask_line(I2S1.intid()); }
    fn unmask(&self) { irq::unmask_line(I2S1.intid()); }
}

/// I2S1's interrupt, on the boot core.
pub fn on_irq() {
    if LIVE.interrupt(|| irq::mask_line(I2S1.intid())) { I2S1.wake(); }
}

/// Starts the thread on `core` and returns the end that speaks. The robot has a speaker once the thread has found
/// the codec.
pub fn start(core: Option<usize>) -> LiveSpeaker {
    if sched_arm64::spawn_kernel_thread(speaker_main, ptr::null_mut(), core).is_none() {
        kprintln!("[microduck] no speaker: no thread");
        return LiveSpeaker::absent();
    }
    LiveSpeaker::new(&LIVE, || I2S1.wake())
}

extern "C" fn speaker_main(_: *mut u8) {
    let mut speaker = match Lifecycle::new(&LIVE, PhysMmio(()), Kernel) {
        Ok(speaker) => speaker,
        Err(e) => return kprintln!("[microduck] no speaker: {:?}", e),
    };
    kprintln!("[microduck] speaker: ready, off until somebody speaks");
    while let Some(session) = speaker.serve() { kprintln!("[microduck] speaker: {}", session); }
    kprintln!("[microduck] SPEAKER FAULT: no sound for the rest of this boot");
}

/// Silences the speaker ahead of `what`, which goes on even if that takes too long. Only for the thread that has
/// the [`LiveSpeaker`], as its next samples would end the stop.
pub fn stop_for(what: &str) {
    if !LIVE.has_speaker() || LIVE.stop() { return; }
    let start = timer::monotonic_ns();
    I2S1.wake();
    while !LIVE.stop() {
        let left = STOP_NS.saturating_sub(timer::monotonic_ns().saturating_sub(start));
        if left == 0 { break; }
        sched_arm64::futex_wait(LIVE.resting.as_ptr(), 0, left as i64);
    }
    kprintln!("[microduck] speaker: stopped for {}: off={} in {} ms", what, LIVE.stop(), timer::monotonic_ns().saturating_sub(start) / MS);
}
