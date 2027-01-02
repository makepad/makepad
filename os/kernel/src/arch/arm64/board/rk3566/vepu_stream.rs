//! What the MicroDuck sees, as H.264 from the RK3566's own encoder: rk3566.rk3566-vepu540 has the hardware.
//!
//! Three parts that never wait for each other:
//!
//! - [`LiveVepuStream`] on the Wi-Fi thread hands finished pictures to the link. While somebody watches it asks for
//!   the next one at each of its turns, and that keeps the encoder on.
//! - [`Filming`], a thread that sleeps until somebody watches. It turns the encoder on, codes [`FPS`] pictures a
//!   second and turns it off again 5 s after the last request. It sleeps while the encoder works.
//! - The encoder's interrupt masks its line and wakes that thread, see `irq_line`.
//!
//! The pictures go through two slots of [`Live`] without a lock. The reader keeps one still for as long as the link
//! needs, and the thread writes the other one again and again, so the next one read is always the newest.
//!
//! Every picture is a key frame, as the card has no P pictures yet. An encoder that cannot be stopped or turned
//! off, or three failures in a row, end the pictures for this boot. The driver then hears that there are none.
//!
//! The pictures come from a [`Nv12FrameSource`], which is on for as long as the encoder is. On the robot that is the
//! head camera, or a [`TestPattern`] while that does not work, see `csi_camera`.
#![forbid(unsafe_code)]

use super::{csi_camera, emmc_log::Reason, face_reflex_task, headless, irq_line::{DeviceLine, SDMMC1, VEPU540, VICAP}, vepu_memory::{self, PinnedMemory}, PhysMmio};
use crate::arch::arm64::{sched_arm64, timer};
use alloc::{boxed::Box, vec::Vec};
use core::{array, fmt, ptr, sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU8, Ordering}};
use makepad_os_rk3399_soc::mmio::MmioSpace;
use microduck_runtime::{H264Meta, H264Stream, Nv12};
use rk3566_vepu540::{rgb8_to_nv12, ColourRange, Failure, H1Probes, Layer2Scan, Measured, PackedStride, PicSize, Probe, Source, State, Vepu, VepuClock, VepuDma, VepuError, VepuIrq, VepuMmio};

const MS: u64 = 1_000_000;
pub const FPS: u64 = 15;
const PERIOD_NS: u64 = 1_000 * MS / FPS;
/// How long the encoder stays on without a request.
const REST_NS: u64 = 5_000 * MS;
/// After a failure. So many in a row end the pictures for this boot.
const RETRY_NS: u64 = 1_000 * MS;
const TRIES: u32 = 3;
/// For a stop ahead of a reset. A picture takes at most 100 ms.
const STOP_NS: u64 = 500 * MS;

/// The longest picture that is sent. One that does not fit is coded again more coarsely.
pub const SLOT_BYTES: usize = 65_536;
/// A longer picture makes the next ones coarser, one of less than half makes them finer. At [`FPS`] this is
/// 2 Mbit/s, and a picture leaves in one turn of the link.
const AIM_BYTES: usize = 16_384;
const FIRST_QP: u8 = 30;
const FINEST_QP: u8 = 20;
const COARSEST_QP: u8 = 48;

// ---- From the thread to the link ----

/// The thread may write to it.
const FREE: u8 = 0;
const UNREAD: u8 = 1;
/// The reader has it.
const HELD: u8 = 2;

/// Only whoever its state names touches the rest of it.
struct Slot {
    state: AtomicU8,
    len: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    pts_ms: AtomicU32,
    bytes: [AtomicU8; SLOT_BYTES],
}

impl Slot {
    const fn new() -> Self {
        Self { state: AtomicU8::new(FREE), len: AtomicU32::new(0), width: AtomicU32::new(0), height: AtomicU32::new(0), pts_ms: AtomicU32::new(0), bytes: [const { AtomicU8::new(0) }; SLOT_BYTES] }
    }

    fn goes(&self, from: u8, to: u8) -> bool { self.state.compare_exchange(from, to, Ordering::AcqRel, Ordering::Relaxed).is_ok() }
}

/// What the parts share. All zeros at first, so that it takes no room in the kernel's image.
pub struct Live {
    slots: [Slot; 2],
    /// There is an encoder, and nothing has barred it.
    there: AtomicBool,
    /// Somebody asked for pictures since the thread's last look.
    wanted: AtomicBool,
    /// Go off now. The next request ends it.
    stop: AtomicBool,
    /// 0: the encoder is off, and stays so until the thread is woken. A futex word, for [`stop_for`].
    busy: AtomicU32,
}

impl Live {
    pub const fn new() -> Self {
        Self { slots: [const { Slot::new() }; 2], there: AtomicBool::new(false), wanted: AtomicBool::new(false), stop: AtomicBool::new(false), busy: AtomicU32::new(0) }
    }

    /// For the thread: the next picture to be read. The one before it is lost if nobody has read it. False if the
    /// picture is too long.
    pub fn publish(&self, picture: &[u8], size: PicSize, pts_ms: u32) -> bool {
        // First, as the search may take the unread one.
        if picture.len() > SLOT_BYTES { return false; }
        let Some(slot) = self.free_slot() else { return false };
        for (to, from) in slot.bytes.iter().zip(picture) { to.store(*from, Ordering::Relaxed); }
        for (to, value) in [(&slot.len, picture.len() as u32), (&slot.width, size.width()), (&slot.height, size.height()), (&slot.pts_ms, pts_ms)] { to.store(value, Ordering::Relaxed); }
        // First, so that there is never more than one to read.
        self.forget_unread();
        slot.state.store(UNREAD, Ordering::Release);
        true
    }

    fn free_slot(&self) -> Option<&Slot> {
        // The reader has one at most. If it takes the unread one just now, it has given back the other, which the
        // second look finds.
        (0..2).find_map(|_| self.slots.iter().find(|slot| slot.state.load(Ordering::Acquire) == FREE).or_else(|| self.slots.iter().find(|slot| slot.goes(UNREAD, FREE))))
    }

    fn forget_unread(&self) {
        for slot in &self.slots { slot.goes(UNREAD, FREE); }
    }

    pub fn is_there(&self) -> bool { self.there.load(Ordering::Acquire) }

    fn is_stopped(&self) -> bool { self.stop.load(Ordering::Relaxed) }

    /// Asks for the encoder to go off, and returns whether it is.
    pub fn stop(&self) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        // Either this sees that the thread has begun, or the thread sees the stop before it turns anything on.
        fence(Ordering::SeqCst);
        self.busy.load(Ordering::Acquire) == 0
    }
}

/// The Wi-Fi thread's end. Nothing here waits.
pub struct LiveVepuStream {
    /// `None` for a boot without the encoder.
    live: Option<&'static Live>,
    held: Option<&'static Slot>,
    wake: fn(),
}

impl LiveVepuStream {
    pub fn absent() -> Self { Self { live: None, held: None, wake: || {} } }

    /// There is one for each `live`.
    pub fn new(live: &'static Live, wake: fn()) -> Self { Self { live: Some(live), held: None, wake } }

    fn ask(&self) -> Option<&'static Live> {
        let live = self.live.filter(|live| live.is_there())?;
        live.stop.store(false, Ordering::Relaxed);
        live.wanted.store(true, Ordering::Release);
        // Either the thread finds the request before it sleeps, or this finds that it rests.
        fence(Ordering::SeqCst);
        if live.busy.load(Ordering::Relaxed) == 0 { (self.wake)(); }
        Some(live)
    }
}

impl H264Stream for LiveVepuStream {
    fn is_there(&self) -> bool { self.live.is_some_and(Live::is_there) }

    fn hold(&mut self) -> Option<H264Meta> {
        self.release();
        let slot = self.ask()?.slots.iter().find(|slot| slot.goes(UNREAD, HELD))?;
        self.held = Some(slot);
        let [len, width, height, pts_ms] = [&slot.len, &slot.width, &slot.height, &slot.pts_ms].map(|value| value.load(Ordering::Relaxed));
        Some(H264Meta { width: width as u16, height: height as u16, len: len as usize, pts_ms, keyframe: true })
    }

    fn read(&self, offset: usize, out: &mut [u8]) {
        let Some(bytes) = self.held.and_then(|slot| slot.bytes.get(offset..)) else { return };
        for (to, from) in out.iter_mut().zip(bytes) { *to = from.load(Ordering::Relaxed); }
    }

    fn release(&mut self) {
        if let Some(slot) = self.held.take() { slot.state.store(FREE, Ordering::Release); }
    }

    /// Every picture is one.
    fn request_keyframe(&mut self) { self.ask(); }
}

impl Drop for LiveVepuStream {
    fn drop(&mut self) { self.release(); }
}

// ---- The pictures ----

/// Where the pictures come from. Whatever takes long ends soon once `is_stopped`.
pub trait Nv12FrameSource {
    /// How its pictures lie in the buffer. It never changes.
    fn layout(&self) -> Source;
    /// Somebody watches, and the encoder is still off.
    fn start(&mut self, _is_stopped: &dyn Fn() -> bool) {}
    /// Writes the next picture to the encoder's own buffer, which is uncached: whole lines, and no reads. False if
    /// there is no new one. Called [`FPS`] times a second between a start and the stop. May sleep for a camera's next
    /// frame.
    fn next_picture(&mut self, nv12: &mut [u8], is_stopped: &dyn Fn() -> bool) -> bool;
    /// Nobody watches any more. Follows each start, and the encoder is off.
    fn stop(&mut self) {}
}

pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 240;
const fn size(width: usize, height: usize) -> PicSize {
    match PicSize::new(width as u32, height as u32) {
        Ok(size) => size,
        Err(_) => panic!("no size for the encoder"),
    }
}
const PATTERN_SIZE: PicSize = size(WIDTH, HEIGHT);
/// The lines of the bars, which move, and of the counter at the bottom. Between them is the ramp.
const BARS: usize = 160;
const COUNTER: usize = 16;
/// Pixels that the bars move by in each picture. Even, as two pixels share their colour.
const STEP: usize = 4;
/// 16 steps of grey in every 16 pixels: a wrong byte order of the source shows here, where the bars would hide it.
const RAMP: [u8; WIDTH] = {
    let (mut line, mut x) = ([0; WIDTH], 0);
    while x < WIDTH {
        line[x] = (x % 16 * 17) as u8;
        x += 1;
    }
    line
};
const COLOURS: [[u8; 3]; 8] = [[255, 255, 255], [255, 255, 0], [0, 255, 255], [0, 255, 0], [255, 0, 255], [255, 0, 0], [0, 0, 255], [0, 0, 0]];

/// Eight bars that move to the left, a ramp, and the picture's number in 16 binary digits, white for 1.
pub struct TestPattern {
    number: u32,
    /// A line of the bars, twice, so that every shift of it is one piece.
    luma: [u8; 2 * WIDTH],
    chroma: [u8; 2 * WIDTH],
}

impl TestPattern {
    pub fn new() -> Result<Self, VepuError> {
        let mut rgb = [0; WIDTH * 2 * 3];
        for (x, pixel) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() { *pixel = COLOURS[x % WIDTH * COLOURS.len() / WIDTH]; }
        let mut nv12 = [0; WIDTH * 3];
        rgb8_to_nv12(&rgb, const { size(WIDTH, 2) }, &mut nv12)?;
        let twice = |line: usize| array::from_fn(|x| nv12[line * WIDTH + x % WIDTH]);
        Ok(Self { number: 0, luma: twice(0), chroma: twice(2) })
    }
}

impl Nv12FrameSource for TestPattern {
    fn layout(&self) -> Source { Source::nv12(PATTERN_SIZE, ColourRange::Full) }

    fn next_picture(&mut self, nv12: &mut [u8], _: &dyn Fn() -> bool) -> bool {
        let (number, shift) = (self.number, self.number as usize * STEP % WIDTH);
        self.number = number.wrapping_add(1);
        let counter: [u8; WIDTH] = array::from_fn(|x| if number >> (15 - x * 16 / WIDTH) & 1 == 1 { 255 } else { 0 });
        let (luma, chroma) = nv12.split_at_mut(WIDTH * HEIGHT);
        for (y, line) in luma.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
            line.copy_from_slice(if y < BARS { &self.luma[shift..][..WIDTH] } else if y < HEIGHT - COUNTER { &RAMP } else { &counter });
        }
        for (y, line) in chroma.as_chunks_mut::<WIDTH>().0.iter_mut().take(HEIGHT / 2).enumerate() {
            if y < BARS / 2 { line.copy_from_slice(&self.chroma[shift..][..WIDTH]); } else { line.fill(128); }
        }
        true
    }
}

// ---- The encoder ----

/// The encoder with the buffer that its pictures come from.
pub trait Encoder {
    fn state(&self) -> State;
    /// It has coded its first picture in this boot.
    fn is_calibrated(&self) -> bool;
    /// Turns it on, and calibrates it the first time, which overwrites `out` and the source.
    fn bring_up(&mut self, out: &mut [u8]) -> Result<(), VepuError>;
    fn source(&mut self) -> &mut [u8];
    /// Codes the source to `out`, and returns the length.
    fn encode(&mut self, picture: &Source, qp: u8, out: &mut [u8]) -> Result<usize, VepuError>;
    fn power_down(&mut self) -> Result<(), VepuError>;
    /// The registers of the last picture that failed in the hardware.
    fn last_failure(&self) -> Option<Failure> { None }
}

pub struct Silicon<M, I, C> {
    vepu: Vepu<M, PinnedMemory, I, C>,
    source: PinnedMemory,
    /// Of the live pictures.
    size: PicSize,
}

impl<M: VepuMmio, I: VepuIrq, C: VepuClock> Silicon<M, I, C> {
    /// Gets the memory for pictures like `picture`. Touches no register.
    pub fn new(mmio: M, irq: I, clock: C, picture: &Source) -> Option<Self> {
        let memory = PinnedMemory::alloc(Vepu::<M, PinnedMemory, I, C>::memory_bytes(picture.size))?;
        let source = PinnedMemory::alloc(picture.buffer_bytes(PackedStride::Unknown))?;
        kprintln!("[vepu540] memory: {} bytes at {:#x}, pictures of {} bytes at {:#x}", memory.len(), memory.bus(), source.len(), source.bus());
        Some(Self { vepu: Vepu::new(mmio, memory, irq, clock), source, size: picture.size })
    }
}

impl<M: VepuMmio, I: VepuIrq, C: VepuClock> Encoder for Silicon<M, I, C> {
    fn state(&self) -> State { self.vepu.state() }
    fn is_calibrated(&self) -> bool { self.vepu.calibration().length.is_some() }

    #[inline(never)]
    fn bring_up(&mut self, out: &mut [u8]) -> Result<(), VepuError> {
        if self.is_calibrated() { return self.vepu.power_up_and_init().map(|_| ()); }
        let probe = self.vepu.probe_state();
        kprintln!("[vepu540] found: powered={} bus_active={} clocks={:?} {:x?}", probe.powered(), probe.bus_active(), probe.clock_hz(), probe);
        let up = self.vepu.power_up_and_init()?;
        kprintln!("[vepu540] up: version={:#x} mmus={:x?} stale={} {:x?}", up.version, up.mmus, up.stale, &up.stale_words[..up.stale_words.len().min(up.stale as usize)]);
        if let Some(scan) = self.vepu.layer2_scan() { log_layer2(scan); }
        let h1 = self.vepu.calibrate_h1(&mut self.source, out)?;
        let status = h1.encoded.status;
        kprintln!("[vepu540] H1: ok runs={} bytes={} start_code={} irq_us={} {:?} {:?}", h1.runs, h1.encoded.bytes, h1.start_code, status.ns / 1000, h1.calibration, h1.slice);
        kprintln!("[vepu540] H1: sse={} madi={} i16={} i8={} i4={} slices={} write_touched={:?} slice={:02x?}", status.sse, status.madi, status.pnum_i16, status.pnum_i8, status.pnum_i4, status.slices, h1.write_touched, h1.first_slice);
        kprintln!("[vepu540] H1: (bytes, sse) repeat={:?} no_deblock={:?} intra16={:?} variant_error={:x?}", (h1.repeat_bytes, h1.repeat_sse), (h1.no_deblock_bytes, h1.no_deblock_sse), (h1.intra16_bytes, h1.intra16_sse), h1.variant_error);
        // After these lines, so that they are there whatever a probe does.
        let probes = self.vepu.probe_h1(&mut self.source, self.size);
        log_probes(&probes);
        probes.end
    }

    fn source(&mut self) -> &mut [u8] { self.source.bytes() }

    fn encode(&mut self, picture: &Source, qp: u8, out: &mut [u8]) -> Result<usize, VepuError> {
        self.vepu.encode_idr(&mut self.source, picture, qp, out).map(|coded| coded.bytes)
    }

    fn power_down(&mut self) -> Result<(), VepuError> { self.vepu.power_down() }
    fn last_failure(&self) -> Option<Failure> { self.vepu.last_failure() }
}

/// Several words on a line, as there may be hundreds.
#[inline(never)]
fn log_layer2(scan: &Layer2Scan) {
    let (mut line, mut used) = ([(0, 0); 8], 0);
    for word in scan.reset_values() {
        line[used] = word;
        used += 1;
        if used == line.len() {
            kprintln!("[vepu540] layer 2 reset: {:x?}", line);
            used = 0;
        }
    }
    if used != 0 { kprintln!("[vepu540] layer 2 reset: {:x?}", &line[..used]); }
    for (offset, reset, mask) in scan.writable() { kprintln!("[vepu540] layer 2 writable {:#05x} reset={:#010x} mask={:#010x}", offset, reset, mask); }
    if scan.unrestored != 0 { kprintln!("[vepu540] layer 2: {} scanned words did not take their reset value again", scan.unrestored); }
}

#[inline(never)]
fn log_probes(probes: &H1Probes) {
    kprintln!("[vepu540] H1 probe: two tones each, as (bytes, sse, i16, i8, i4, slices), all in {} us", probes.ns / 1000);
    for probe in &probes.pictures { log_probe("H1 probe:", probe); }
    for probe in probes.live_checks.iter().flatten() { log_probe("live_check", probe); }
    kprintln!("[vepu540] H1 probe: live_profile={} end={:x?}", probes.live.name(), probes.end);
}

fn log_probe(what: &str, probe: &Probe) {
    let Probe { profile, size, tones: [t1, t2], touched } = probe;
    kprintln!("[vepu540] {} {} {}x{} t1={} t2={} touched={:?}", what, profile.name(), size.width(), size.height(), Found(t1), Found(t2), touched);
}

struct Found<'a>(&'a Result<Measured, VepuError>);

impl fmt::Display for Found<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Ok(Measured { bytes, sse, i16, i8, i4, slices }) => write!(f, "({bytes}, {sse}, {i16}, {i8}, {i4}, {slices})"),
            Err(e) => write!(f, "{e:x?}"),
        }
    }
}

/// A device's line, for the one thread that sleeps on it.
pub struct LineIrq {
    pub line: &'static DeviceLine,
    pub now_ns: fn() -> u64,
}

impl LineIrq {
    /// Sleeps until the interrupt has come and the device is `ready`, `timeout_ns` at most. Returns whether both
    /// are so: a device that is ready without an interrupt does not count.
    pub fn wait_for(&mut self, timeout_ns: u64, ready: impl FnMut() -> bool) -> bool { self.wait_unless(timeout_ns, ready, || false) }

    /// [`Self::wait_for`], which also ends once `is_over`. Whoever makes it so wakes the line.
    pub fn wait_unless(&mut self, timeout_ns: u64, mut ready: impl FnMut() -> bool, is_over: impl Fn() -> bool) -> bool {
        let fired = || self.line.counts().0;
        let (end, mut seen, mut has_run) = ((self.now_ns)().saturating_add(timeout_ns), fired(), false);
        loop {
            // Only the handler counts: the status alone can be ahead of it, and then the line must stay unmasked.
            let count = fired();
            if count != seen {
                (seen, has_run) = (count, true);
                if ready() { return true; }
            }
            let left = end.saturating_sub((self.now_ns)());
            if left == 0 || is_over() || !self.line.can_park() { return has_run && ready(); }
            self.line.park(left, || {}, || fired() != seen);
        }
    }
}

impl VepuIrq for LineIrq {
    fn wait_frame_done(&mut self, timeout_ns: u64, ready: impl FnMut() -> bool) -> bool { self.wait_for(timeout_ns, ready) }
}

struct Registers<M>(M);

impl<M: MmioSpace> VepuMmio for Registers<M> {
    fn read32(&mut self, address: u32) -> u32 { self.0.read32(address.into()) }
    fn write32(&mut self, address: u32, value: u32) { self.0.write32(address.into(), value) }
    fn dma_barrier(&mut self) { vepu_memory::barrier(); }
}

impl<M: MmioSpace> VepuClock for Registers<M> {
    fn now_ns(&mut self) -> u64 { self.0.now_us() * 1000 }
    fn delay_us(&mut self, us: u32) { self.0.delay_us(us.into()) }
}

// ---- The thread ----

/// The kernel around the thread.
pub trait Host {
    fn now_ns(&self) -> u64;
    /// Sleeps for `ns`, or until somebody wakes this thread.
    fn sleep(&self, ns: u64);
    /// Wakes whoever sleeps on `busy`, which has changed.
    fn wake_stopper(&self, busy: &AtomicU32);
    /// There is a picture to read.
    fn wake_reader(&self);
    /// Stores the log's lines so far, in case the next step hangs.
    fn store_log(&self);
}

/// One time that the encoder was on.
pub struct Session {
    /// Why it ended ahead of its time.
    pub ended: Result<(), VepuError>,
    /// Whether its power went off.
    pub off: Result<(), VepuError>,
    pub pictures: u32,
    pub failed: u32,
    /// Pictures longer than a slot.
    pub too_long: u32,
    bytes: u64,
    longest_us: u64,
    ms: u64,
}

impl fmt::Display for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "on for {} ms, pictures={} mean_bytes={} longest_us={} failed={} too_long={} off={:?}", self.ms, self.pictures, self.bytes / u64::from(self.pictures.max(1)), self.longest_us, self.failed, self.too_long, self.off)?;
        if let Err(e) = &self.ended { write!(f, " ended by {e:x?}")?; }
        Ok(())
    }
}

/// Turns the encoder on and off and feeds it. It alone touches it.
pub struct Filming<E, S, H> {
    live: &'static Live,
    encoder: E,
    source: S,
    host: H,
    /// What the encoder has just coded.
    coded: Box<[u8]>,
    qp: u8,
    /// Failures in a row.
    failed: u32,
}

impl<E: Encoder, S: Nv12FrameSource, H: Host> Filming<E, S, H> {
    /// From then on the robot has pictures. Nothing is turned on yet. `None` without memory.
    pub fn new(live: &'static Live, encoder: E, source: S, host: H) -> Option<Self> {
        let mut coded = Vec::new();
        coded.try_reserve_exact(SLOT_BYTES).ok()?;
        coded.resize(SLOT_BYTES, 0);
        live.there.store(true, Ordering::Release);
        Some(Self { live, encoder, source, host, coded: coded.into_boxed_slice(), qp: FIRST_QP, failed: 0 })
    }

    /// Sleeps until somebody watches, and films for them. `None` once the encoder is not to be used any more in this
    /// boot.
    pub fn serve(&mut self) -> Option<Session> {
        if !self.live.is_there() { return None; }
        self.wait_for_viewer();
        let session = self.film();
        // The next viewer wants the present.
        self.live.forget_unread();
        if session.off.is_err() || self.encoder.state() == State::Dead || self.failed >= TRIES { self.live.there.store(false, Ordering::Release); }
        // A stop has nothing to wait for from here on.
        self.live.busy.store(0, Ordering::Release);
        self.host.wake_stopper(&self.live.busy);
        if session.ended.is_err() && self.live.is_there() { self.rest(RETRY_NS); }
        Some(session)
    }

    fn wait_for_viewer(&self) {
        // See `LiveVepuStream::ask`.
        fence(Ordering::SeqCst);
        while !self.live.wanted.swap(false, Ordering::Acquire) || self.is_stopped() { self.host.sleep(u64::MAX); }
        self.live.busy.store(1, Ordering::Relaxed);
        // See `Live::stop`.
        fence(Ordering::SeqCst);
    }

    fn is_stopped(&self) -> bool { self.live.is_stopped() }

    #[inline(never)]
    fn film(&mut self) -> Session {
        let start_ns = self.host.now_ns();
        let mut session = Session { ended: Ok(()), off: Ok(()), pictures: 0, failed: 0, too_long: 0, bytes: 0, longest_us: 0, ms: 0 };
        if self.is_stopped() { return session; }
        let live = self.live;
        self.source.start(&|| live.is_stopped());
        if !self.is_stopped() {
            session.ended = self.bring_up().and_then(|()| self.attend(&mut session));
            session.off = self.encoder.power_down();
        }
        self.source.stop();
        session.ms = self.host.now_ns().saturating_sub(start_ns) / MS;
        session
    }

    fn bring_up(&mut self) -> Result<(), VepuError> {
        let is_first = !self.encoder.is_calibrated();
        if is_first {
            kprintln!("[vepu540] first start: power, identity, then grey pictures and probes");
            self.host.store_log();
        }
        let up = self.encoder.bring_up(&mut self.coded);
        if let Err(e) = &up {
            self.failed += 1;
            kprintln!("[vepu540] no start, {} in a row: {:x?}, {:x?}", self.failed, e, self.encoder.last_failure());
        }
        if is_first { self.host.store_log(); }
        up
    }

    /// Returns once nobody has asked for a picture for [`REST_NS`], or after a stop.
    fn attend(&mut self, session: &mut Session) -> Result<(), VepuError> {
        let mut due_ns = self.host.now_ns();
        let mut asked_ns = due_ns;
        while !self.is_stopped() {
            let now_ns = self.host.now_ns();
            if self.live.wanted.swap(false, Ordering::Relaxed) { asked_ns = now_ns; }
            if now_ns.saturating_sub(asked_ns) >= REST_NS { break; }
            if now_ns < due_ns {
                self.host.sleep(due_ns - now_ns);
                continue;
            }
            // Pictures that came too late are not made up for.
            due_ns = (due_ns + PERIOD_NS).max(now_ns);
            if let Err(e) = self.take_picture(session) {
                (self.failed, session.failed) = (self.failed + 1, session.failed + 1);
                // The first ones tell enough, and a log has an end.
                if session.failed <= TRIES { kprintln!("[vepu540] picture failed: {:x?}, {:x?}", e, self.encoder.last_failure()); }
                if self.encoder.state() != State::Ready || self.failed >= TRIES { return Err(e); }
            }
        }
        Ok(())
    }

    fn take_picture(&mut self, session: &mut Session) -> Result<(), VepuError> {
        let live = self.live;
        if !self.source.next_picture(self.encoder.source(), &|| live.is_stopped()) { return Ok(()); }
        // The source may have slept until its picture came.
        let now_ns = self.host.now_ns();
        let layout = self.source.layout();
        let (width, height) = (layout.size.width() as usize, layout.size.height() as usize);
        if let Some((y, uv)) = self.encoder.source().split_at_checked(width * height) {
            face_reflex_task::offer(now_ns, &Nv12 { y, uv, width, height, y_stride: width, uv_stride: width });
        }
        let len = match self.encoder.encode(&layout, self.qp, &mut self.coded) {
            Ok(len) => len,
            Err(VepuError::OutputTooSmall { needed }) => {
                session.too_long += 1;
                self.qp = next_qp(self.qp, needed);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        session.longest_us = session.longest_us.max(self.host.now_ns().saturating_sub(now_ns) / 1000);
        (self.failed, self.qp) = (0, next_qp(self.qp, len));
        if self.live.publish(&self.coded[..len], layout.size, (now_ns / MS) as u32) {
            session.pictures += 1;
            session.bytes += len as u64;
            self.host.wake_reader();
        }
        Ok(())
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

/// The QP after a picture of `len` bytes. 6 more halve a picture, roughly.
fn next_qp(qp: u8, len: usize) -> u8 {
    let next = if len > 2 * AIM_BYTES { qp + 6 } else if len > AIM_BYTES { qp + 1 } else if len < AIM_BYTES / 2 { qp - 1 } else { qp };
    next.clamp(FINEST_QP, COARSEST_QP)
}

// ---- The robot's ----

static LIVE: Live = Live::new();

struct Kernel;

impl Host for Kernel {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn sleep(&self, ns: u64) { VEPU540.sleep(ns); }
    fn wake_stopper(&self, busy: &AtomicU32) { sched_arm64::futex_wake(busy.as_ptr(), 1); }
    fn wake_reader(&self) { SDMMC1.wake(); }
    fn store_log(&self) { headless::flush_boot_log(Reason::Progress); }
}

/// Starts the thread on `core` and returns the end that hands out pictures. The robot has them once the thread has
/// its memory.
pub fn start(core: Option<usize>) -> LiveVepuStream {
    if sched_arm64::spawn_kernel_thread(vepu_main, ptr::null_mut(), core).is_none() {
        kprintln!("[vepu540] no pictures: no thread");
        return LiveVepuStream::absent();
    }
    LiveVepuStream::new(&LIVE, || VEPU540.wake())
}

extern "C" fn vepu_main(_: *mut u8) {
    let filming = csi_camera::open().ok().and_then(|source| {
        let irq = LineIrq { line: &VEPU540, now_ns: timer::monotonic_ns };
        let encoder = Silicon::new(Registers(PhysMmio(())), irq, Registers(PhysMmio(())), &source.layout())?;
        Filming::new(&LIVE, encoder, source, Kernel)
    });
    let Some(mut filming) = filming else { return kprintln!("[vepu540] no pictures: no memory") };
    kprintln!("[vepu540] ready, off until somebody watches");
    while let Some(session) = filming.serve() {
        let (fired, missed) = VEPU540.counts();
        kprintln!("[vepu540] {} irqs={}/{} vicap_irqs={:?}", session, fired, missed, VICAP.counts());
    }
    kprintln!("[vepu540] FAULT: no pictures for the rest of this boot");
}

/// Turns the encoder and the camera off ahead of `what`, which goes on even if that takes too long. Only for the thread that has
/// the [`LiveVepuStream`], as its next request would end the stop.
pub fn stop_for(what: &str) {
    if LIVE.stop() { return; }
    let start = timer::monotonic_ns();
    // The thread sleeps on one of them.
    VEPU540.wake();
    VICAP.wake();
    while !LIVE.stop() {
        let left = STOP_NS.saturating_sub(timer::monotonic_ns().saturating_sub(start));
        if left == 0 { break; }
        sched_arm64::futex_wait(LIVE.busy.as_ptr(), 1, left as i64);
    }
    kprintln!("[vepu540] stopped for {}: off={} in {} ms", what, LIVE.stop(), timer::monotonic_ns().saturating_sub(start) / MS);
}
