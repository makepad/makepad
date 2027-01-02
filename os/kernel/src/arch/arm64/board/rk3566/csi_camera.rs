//! The MicroDuck's head camera as the pictures of `vepu_stream`, on that thread: the GC2093 through the CSI host
//! and the VICAP, rk3566.rk3566-csi-gc2093. 1920x1080 raw pixels become 320x180, between two black bars in a
//! picture of 320x240.
//!
//! The camera runs only while somebody watches. Its first start in a boot takes the gates of the specification's
//! "Stage B validation order" up to the lanes at rest, and the log is stored ahead of each, so that a bus that
//! hangs names itself. A camera that does not start, or fails [`TRIES`] times without a good picture between,
//! leaves the viewer with the [`TestPattern`]. The next viewer gets another try.
//!
//! The VICAP fills two buffers in turn, and has both for the whole boot: they are never given back, and its MMU
//! confines it to them from the first capture on. So nothing here needs to know when its DMA has finished. A
//! frame is copied in the 40 ms in which the VICAP writes to the other buffer, and the copy is dropped if its
//! buffer was started again meanwhile. Whatever goes wrong there, a picture is spoilt and nothing else.
#![forbid(unsafe_code)]

use super::{camera_prep, emmc_log::Reason, headless, irq_line::VICAP, vepu_memory::{self, PinnedMemory}, vepu_stream::{LineIrq, Nv12FrameSource, TestPattern, HEIGHT, WIDTH}, wiring, PhysMmio};
use crate::arch::arm64::timer;
use alloc::vec::Vec;
use makepad_os_rk3399_soc::{i2c::I2c, mmio::MmioSpace, SocError};
use rk3566_csi::{
    raw10_to_nv12_copied, survey, AutoExposure, BayerOrder, Camera, CameraError, CameraI2c, CameraMmio, ClockLane, Conversion, ConvertError, FrameLayout, FrameRing,
    FrameSize, Gc2093Minimal, I2cError, MclkSource, Meter, Nv12Layout, OutputSize, Phase, PhyUnread, PhysRange, PixelFormat, ReceiverConfig, VicapIrq, BLOCK_LINES,
    GPLL_HZ, ID_READS, PAGE_SIZE, START_EXPOSURE,
};
use rk3566_vepu540::{Source, VepuDma, VepuError};

const US: u64 = 1_000;
const MS: u64 = 1_000 * US;

/// The GPLL's two words at 24 MHz x 99 / 2 = [`GPLL_HZ`], the only setting whose rate is known.
const GPLL: [(u32, u32); 2] = [(0xfdd2_0040, 0x2063), (0xfdd2_0044, 0x1441)];
const MCLK: MclkSource = MclkSource::Gpll27Mhz { gpll_hz: GPLL_HZ };
/// What received without an error on the robot.
const RECEIVER: ReceiverConfig = ReceiverConfig { lane_mbps: 594, clock_lane: ClockLane::NonContinuous };
/// After the configuration, for the sensor's PLL. Generous, as its datasheet's value is not known.
const SETTLE_US: u32 = 10_000;
/// 2200 x 1354 clocks at 24.93 frames a second.
const FRAME_US: u32 = 40_200;
/// A sensor that sends causes an event every 33 ms at least.
const SILENCE_NS: u64 = 50 * MS;
/// Failures without a good picture between them.
const TRIES: u32 = 3;
/// Copies in a row that took longer than a frame.
const MOST_LATE: u32 = 3;
/// Failures that the log gets of one viewer.
const LOGGED: u32 = 6;

/// One halfword for each pixel, so that a pixel needs no unknown bit order.
const LAYOUT: FrameLayout = FrameLayout::unpadded(FrameSize::Full1080, PixelFormat::Raw10In16);
const STRIDE: usize = LAYOUT.stride as usize;
const FRAME_BYTES: usize = STRIDE * 1080;
/// What the VICAP's MMU maps of a buffer.
const MAPPED_BYTES: u64 = (FRAME_BYTES as u64).next_multiple_of(PAGE_SIZE as u64);
/// The first level of the page table and two tables of the second.
const TABLE_BYTES: usize = 3 * PAGE_SIZE as usize;
const BAYER: BayerOrder = BayerOrder::Rggb;
/// The darkest pixels of the robot's first frames were 53 and 54.
const BLACK: u16 = 50;

const PICTURE_BYTES: usize = WIDTH * HEIGHT * 3 / 2;
const LIVE: OutputSize = OutputSize::W320H180;
/// The black lines above the camera's, and as many below.
const BAR: usize = (HEIGHT - LIVE.lines()) / 2;
/// Of the camera's first pixel.
const LIVE_START: usize = BAR * WIDTH;
/// From there on. The chroma plane has half the lines.
const LIVE_LAYOUT: Nv12Layout = Nv12Layout { stride: WIDTH as u32, chroma_offset: (WIDTH * HEIGHT + BAR / 2 * WIDTH - LIVE_START) as u32 };
const _: () = assert!(LIVE.width() == WIDTH && BAR % 2 == 0);

/// Why the camera does not start, or not go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Somebody needs this thread to end. No failure.
    Stopped,
    /// The GPLL's words are not those of its known rate.
    Gpll([u32; 2]),
    Camera(CameraError),
    /// So many good reads of the chip ID, and what the next one was.
    ChipId(u32, Option<CameraError>),
    NoMemory,
    /// Two frames in a row had an error.
    BadFrames,
    /// The copies take longer than the VICAP needs to come back to their buffer. Holds the last one's time in us.
    TooSlow(u64),
    Convert(ConvertError),
}

impl From<CameraError> for Fault {
    fn from(error: CameraError) -> Self { Self::Camera(error) }
}

/// The kernel around the camera.
pub trait Host {
    fn now_ns(&self) -> u64;
    /// See [`VicapIrq::wait`]. Ends early once `is_over`, which a wake of the line has it look at.
    fn wait(&self, timeout_ns: u64, is_over: &dyn Fn() -> bool, ready: &mut dyn FnMut() -> bool) -> bool;
    /// Stores the log's lines so far, in case the next step hangs.
    fn store_log(&self);
}

struct Line<'a, H> { host: &'a H, is_over: &'a dyn Fn() -> bool }

impl<H: Host> VicapIrq for Line<'_, H> {
    fn wait(&mut self, timeout_ns: u64, mut ready: impl FnMut() -> bool) -> bool { self.host.wait(timeout_ns, self.is_over, &mut ready) }
}

/// All of the boot's memory for the camera.
struct Memory {
    frames: [PinnedMemory; 2],
    ring: FrameRing<'static>,
    /// Some raw lines, and the picture that they become, in the CPU's caches. The bars are in it from the start.
    lines: Vec<u8>,
    picture: Vec<u8>,
}

impl Memory {
    #[inline(never)]
    fn alloc() -> Result<Self, Fault> {
        let cached = |len: usize| {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(len).ok()?;
            bytes.resize(len, 0);
            Some(bytes)
        };
        let (lines, mut picture) = (cached(BLOCK_LINES * STRIDE).ok_or(Fault::NoMemory)?, cached(PICTURE_BYTES).ok_or(Fault::NoMemory)?);
        picture[WIDTH * HEIGHT..].fill(128);
        // These are never given back, so they come last.
        let pinned = |len| PinnedMemory::alloc(len).ok_or(Fault::NoMemory);
        let (tables, frames) = (pinned(TABLE_BYTES)?, [pinned(MAPPED_BYTES as usize)?, pinned(MAPPED_BYTES as usize)?]);
        let buffers = [0, 1].map(|slot: usize| PhysRange { start: frames[slot].bus(), len: MAPPED_BYTES });
        let ring = FrameRing::new(LAYOUT, buffers, tables.into_page_tables().ok_or(Fault::NoMemory)?)?;
        kprintln!("[csi] frames at {:x?}, for the VICAP at {:x?}, table at {:#x}", buffers, ring.map().frames(), ring.map().directory());
        Ok(Self { frames, ring, lines, picture })
    }
}

/// What one viewer got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub pictures: u32,
    /// Frames with an error, and copies that came too late.
    pub bad: u32,
    pub late: u32,
    pub failures: u32,
    longest_us: u64,
}

/// The head camera, or the test pattern in its place.
pub struct HeadCamera<M, C, H> {
    io: M,
    i2c: C,
    host: H,
    camera: Camera,
    sensor: Gc2093Minimal,
    memory: Option<Memory>,
    auto: AutoExposure,
    pattern: TestPattern,
    is_live: bool,
    /// Nothing may start it again in this boot.
    is_barred: bool,
    /// The sensor and its lanes have passed their gates in this boot.
    is_proven: bool,
    /// PD_VI was off, and is to go off again if no capture ran.
    took_power: bool,
    /// Failures, and late copies, since the last good picture.
    failed: u32,
    late: u32,
    counts: Counts,
}

impl<M: CameraMmio, C: CameraI2c, H: Host> HeadCamera<M, C, H> {
    /// Touches nothing yet.
    pub fn new(io: M, i2c: C, host: H) -> Result<Self, VepuError> {
        Ok(Self { io, i2c, host, camera: Camera::new(), sensor: Gc2093Minimal::new(RECEIVER), memory: None, auto: AutoExposure::new(BLACK), pattern: TestPattern::new()?,
            is_live: false, is_barred: false, is_proven: false, took_power: false, failed: 0, late: 0, counts: Counts::default() })
    }

    #[cfg(not(target_os = "none"))]
    pub fn is_live(&self) -> bool { self.is_live }
    #[cfg(not(target_os = "none"))]
    pub fn counts(&self) -> Counts { self.counts }

    /// Starts the camera unless it has failed too often for this viewer.
    fn go_live(&mut self, is_stopped: &dyn Fn() -> bool) {
        while !self.is_live && !self.is_barred && self.failed < TRIES {
            match self.start_capture(is_stopped) {
                Ok(()) => self.is_live = true,
                Err(fault) => {
                    self.fail(fault);
                    if fault == Fault::Stopped { return; }
                }
            }
        }
        if !self.is_live { kprintln!("[csi] live: no camera, the test pattern in its place"); }
    }

    /// Turns the camera off after `fault`, which the log gets with what the hardware shows.
    #[inline(never)]
    fn fail(&mut self, fault: Fault) {
        self.is_live = false;
        if fault != Fault::Stopped {
            (self.failed, self.counts.failures) = (self.failed + 1, self.counts.failures + 1);
            if self.counts.failures <= LOGGED {
                kprintln!("[csi] live: {:x?}, {} in a row, phase={:?} probe={:x?} stats={:?}", fault, self.failed, self.camera.phase(), self.camera.probe_failure(), self.camera.stats());
                let phy = (self.camera.phy_state(&mut self.io), self.camera.receiver_errors(&mut self.io));
                kprintln!("[csi] live: phy and host={:x?} vicap={:x?}", phy, self.camera.capture_registers(&mut self.io));
            }
        }
        let off = self.shut_down();
        self.is_barred |= self.camera.containment_loss().is_some() || fault == Fault::NoMemory || off.is_err();
        if self.is_barred { kprintln!("[csi] FAULT: no camera for the rest of this boot: off={:x?} containment_loss={:x?}", off, self.camera.containment_loss()); }
    }

    fn begin(&self, is_stopped: &dyn Fn() -> bool, what: &str) -> Result<(), Fault> {
        if is_stopped() { return Err(Fault::Stopped); }
        if !self.is_proven {
            kprintln!("[csi] {}", what);
            self.host.store_log();
        }
        Ok(())
    }

    /// From a camera that is off to one that sends. After the first capture of the boot only the sensor and the
    /// link start anew.
    #[inline(never)]
    fn start_capture(&mut self, is_stopped: &dyn Fn() -> bool) -> Result<(), Fault> {
        let resumes = self.camera.phase() == Phase::Quarantined;
        self.begin(is_stopped, "gate 0: pads, power and clock")?;
        if !resumes { self.open_domain()?; }
        if !self.is_proven { self.prove(is_stopped)?; }
        self.begin(is_stopped, "gate 2: the capture, armed ahead of the stream")?;
        if self.memory.is_none() { self.memory = Some(Memory::alloc()?); }
        let Some(memory) = &mut self.memory else { return Err(Fault::NoMemory) };
        self.camera.power_on(&mut self.io, &mut self.i2c, MCLK)?;
        self.sensor = Gc2093Minimal::new(RECEIVER);
        self.sensor.configure(&mut self.i2c)?;
        self.io.delay_us(SETTLE_US);
        if resumes {
            memory.ring.rearm(&mut self.camera, &mut self.io, RECEIVER, u32::MAX)?;
        } else {
            self.camera.start_receiver(&mut self.io, RECEIVER)?;
            memory.ring.arm(&mut self.camera, &mut self.io, u32::MAX)?;
        }
        // As bright as the last time. The configuration has the exposure of a first start.
        let exposure = if self.auto.has_gains() { self.sensor.set_exposure(&mut self.i2c, self.auto.exposure()).unwrap_or(START_EXPOSURE) } else { START_EXPOSURE };
        self.auto.exposure_is(exposure);
        self.camera.start_stream(&mut self.i2c, &mut self.sensor)?;
        self.late = 0;
        if self.counts.failures <= LOGGED { kprintln!("[csi] live: started 1920x1080 -> {}x{} in {}x{} NV12, resumed={}", LIVE.width(), LIVE.lines(), WIDTH, HEIGHT, resumes); }
        Ok(())
    }

    /// Gate 0, and PD_VI on. Without a fault nothing was written before the pads and the clock were right.
    #[inline(never)]
    fn open_domain(&mut self) -> Result<(), Fault> {
        let seen = survey(&mut self.io);
        let gpll = GPLL.map(|(address, _)| self.io.read32(address));
        if !self.is_proven { kprintln!("[csi] gate 0: gpll={:x?} {:x?}", gpll, seen); }
        seen.pads?;
        if gpll != GPLL.map(|(_, known)| known) { return Err(Fault::Gpll(gpll)); }
        self.took_power |= seen.phy == Err(PhyUnread::PowerDomainOff);
        Ok(self.camera.power_up_domain(&mut self.io)?)
    }

    /// Gates 1 and 2a: the chip ID again and again, then the lanes at rest. The sensor is off again afterwards.
    #[inline(never)]
    fn prove(&mut self, is_stopped: &dyn Fn() -> bool) -> Result<(), Fault> {
        self.begin(is_stopped, "gate 1: 27 MHz and 100 reads of the chip ID")?;
        let id = self.camera.probe_chip_id(&mut self.io, &mut self.i2c, MCLK)?;
        kprintln!("[csi] gate 1: chip ID 0x2093 in {}/{} reads, failure={:x?}", id.good, ID_READS, id.failure);
        if !id.passed() { return Err(Fault::ChipId(id.good, id.failure)); }
        self.begin(is_stopped, "gate 2a: lanes at rest")?;
        self.camera.power_on(&mut self.io, &mut self.i2c, MCLK)?;
        let found = self.camera.probe_stop_state(&mut self.io, RECEIVER)?;
        kprintln!("[csi] gate 2a: {:x?}", found);
        self.camera.power_off(&mut self.io)?;
        self.is_proven = true;
        Ok(())
    }

    /// Waits for the next frame and converts it. False if there is none to show this time.
    fn take_frame(&mut self, is_stopped: &dyn Fn() -> bool) -> Result<bool, Fault> {
        let Some(memory) = &mut self.memory else { return Err(Fault::NoMemory) };
        let next = self.camera.next_frame(&mut self.io, &mut Line { host: &self.host, is_over: is_stopped }, SILENCE_NS);
        if next.is_err() && is_stopped() { return Ok(false); }
        let Some(slot) = next? else {
            self.counts.bad += 1;
            return if self.camera.stats().is_some_and(|stats| stats.needs_restart()) { Err(Fault::BadFrames) } else { Ok(false) };
        };
        let (start_ns, mut meter, correction) = (self.host.now_ns(), Meter::default(), self.auto.correction());
        let frame = &memory.frames[usize::from(slot)];
        let copy = |at: usize, lines: &mut [u8]| {
            frame.read_from_device(at, lines);
            meter.add(lines, STRIDE, BAYER);
        };
        let conversion = Conversion { size: LIVE, bayer: BAYER, packed: None, correction };
        let converted = raw10_to_nv12_copied(copy, &mut memory.lines, &LAYOUT, &conversion, &LIVE_LAYOUT, &mut memory.picture[LIVE_START..]);
        let conv_us = self.host.now_ns().saturating_sub(start_ns) / US;
        self.counts.longest_us = self.counts.longest_us.max(conv_us);
        if !self.camera.is_frame_whole(&mut self.io, slot)? {
            (self.late, self.counts.late) = (self.late + 1, self.counts.late + 1);
            return if self.late < MOST_LATE { Ok(false) } else { Err(Fault::TooSlow(conv_us)) };
        }
        converted.map_err(Fault::Convert)?;
        let is_first = !self.auto.has_gains();
        if let Some(lines) = self.auto.follow(&meter) {
            // A busy bus is no reason to stop: the gains do what they can, and the next look tries again.
            if let Ok(lines) = self.sensor.set_exposure(&mut self.i2c, lines) { self.auto.exposure_is(lines); }
        }
        // The boot's first frame only sets the gains.
        if is_first { return Ok(false); }
        (self.late, self.failed) = (0, 0);
        let counts = &mut self.counts;
        counts.pictures += 1;
        let number = counts.pictures - 1;
        // Less and less often: a viewer may stay for days.
        if number == 0 || number >= 1024 && number.is_power_of_two() {
            let live = &memory.picture[LIVE_START..][..WIDTH * LIVE.lines()];
            let mean = live.iter().map(|&y| u32::from(y)).sum::<u32>() / live.len() as u32;
            kprintln!("[csi] live: frame {} conv_us={} mean_y={} corr=({:?}, black {}) exposure={} bad={} late={}", number, conv_us, mean, correction.gain, BLACK, self.auto.exposure(), counts.bad, counts.late);
        }
        Ok(true)
    }

    /// Ends whatever goes on. The sensor is in reset afterwards. If a capture ran, its halted DMA stays confined, in
    /// a domain that keeps its power. Otherwise the receiver is off, and the domain as it was found.
    #[inline(never)]
    fn shut_down(&mut self) -> Result<(), CameraError> {
        let Self { io, i2c, host, camera, sensor, took_power, .. } = self;
        if camera.phase() == Phase::Capturing {
            // The halt ends the DMA also if it fails, and the sensor's reset a stream that does not stop.
            let _ = match camera.stop_stream(i2c, sensor) {
                Ok(()) => camera.stop(io, &mut Line { host, is_over: &|| false }, FRAME_US).map(|_| ()),
                Err(_) => camera.abort(io),
            };
            if camera.phase() == Phase::Capturing { camera.abort(io)?; }
        }
        if camera.phase() == Phase::ReceiverStopping { camera.stop_receiver(io)?; }
        match camera.phase() {
            Phase::Quarantined => return camera.hold_sensor(io),
            Phase::Off => {}
            _ => camera.power_off(io)?,
        }
        if *took_power {
            camera.power_down_domain(io)?;
            *took_power = false;
        }
        Ok(())
    }
}

impl<M: CameraMmio, C: CameraI2c, H: Host> Nv12FrameSource for HeadCamera<M, C, H> {
    fn layout(&self) -> Source { self.pattern.layout() }

    fn start(&mut self, is_stopped: &dyn Fn() -> bool) {
        (self.failed, self.counts) = (0, Counts::default());
        self.go_live(is_stopped);
        self.host.store_log();
    }

    fn next_picture(&mut self, nv12: &mut [u8], is_stopped: &dyn Fn() -> bool) -> bool {
        if self.is_live {
            match self.take_frame(is_stopped) {
                Ok(true) => {
                    let (Some(memory), Some(to)) = (&self.memory, nv12.get_mut(..PICTURE_BYTES)) else { return false };
                    to.copy_from_slice(&memory.picture);
                    return true;
                }
                Ok(false) => return false,
                Err(fault) => {
                    self.fail(fault);
                    self.go_live(is_stopped);
                    if self.is_live || is_stopped() { return false; }
                }
            }
        }
        self.pattern.next_picture(nv12, is_stopped)
    }

    fn stop(&mut self) {
        if !core::mem::take(&mut self.is_live) { return; }
        let off = self.shut_down();
        // A sensor that is not known to be off may send into the next start.
        self.is_barred |= off.is_err() || self.camera.containment_loss().is_some();
        kprintln!("[csi] live: stopped, {:?} exposure={} gain={:?} off={:x?} phase={:?}", self.counts, self.auto.exposure(), self.auto.correction().gain, off, self.camera.phase());
    }
}

// ---- The robot's ----

/// Waits of this length and more are slept.
const SLEEP_US: u32 = 1_000;

struct Registers<M>(M);

impl<M: MmioSpace> CameraMmio for Registers<M> {
    fn read32(&mut self, address: u32) -> u32 { self.0.read32(address.into()) }
    fn write32(&mut self, address: u32, value: u32) { self.0.write32(address.into(), value) }
    fn delay_us(&mut self, us: u32) {
        if us >= SLEEP_US && VICAP.can_park() { sleep(u64::from(us) * US) } else { self.0.delay_us(us.into()) }
    }
    fn dma_barrier(&mut self) { vepu_memory::barrier(); }
}

/// For all of `ns`, whatever wakes the thread.
fn sleep(ns: u64) {
    let end = timer::monotonic_ns() + ns;
    loop {
        let left = end.saturating_sub(timer::monotonic_ns());
        if left == 0 { return; }
        VICAP.sleep(left);
    }
}

/// The sensor does not stretch the clock. A bus that is stuck ends a start sooner this way.
const BUS_TIMEOUT_US: u64 = 2_000;

/// I2C2 at 375 kHz, which starts with the first transfer: the pads are proven by then.
pub struct Bus<M: MmioSpace + Copy> { io: M, bus: Option<I2c<M>> }

impl<M: MmioSpace + Copy> Bus<M> {
    pub const fn new(io: M) -> Self { Self { io, bus: None } }

    fn open(&mut self) -> Result<&mut I2c<M>, I2cError> {
        if self.bus.is_none() { self.bus = Some(wiring::camera_bus(self.io).map_err(bus_error)?.with_timeout_us(BUS_TIMEOUT_US)); }
        self.bus.as_mut().ok_or(I2cError::Bus)
    }
}

fn bus_error(error: SocError) -> I2cError {
    match error {
        SocError::Nak => I2cError::Nack,
        SocError::Timeout => I2cError::Timeout,
        _ => I2cError::Bus,
    }
}

impl<M: MmioSpace + Copy> CameraI2c for Bus<M> {
    fn write(&mut self, address: u8, bytes: &[u8]) -> Result<(), I2cError> { self.open()?.write_plain(address, bytes).map_err(bus_error) }
    fn write_read(&mut self, address: u8, out: &[u8], input: &mut [u8]) -> Result<(), I2cError> {
        // The controller sends the register of a read by itself, and the sensor's have two bytes.
        let &[high, low] = out else { return Err(I2cError::Bus) };
        self.open()?.read_reg16(address, u16::from_be_bytes([high, low]), input).map_err(bus_error)
    }
}

pub struct Kernel;

impl Host for Kernel {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn store_log(&self) { headless::flush_boot_log(Reason::Progress); }
    fn wait(&self, timeout_ns: u64, is_over: &dyn Fn() -> bool, ready: &mut dyn FnMut() -> bool) -> bool {
        LineIrq { line: &VICAP, now_ns: timer::monotonic_ns }.wait_unless(timeout_ns, ready, is_over)
    }
}

/// The robot's camera. Touches nothing yet.
pub fn open() -> Result<HeadCamera<impl CameraMmio, Bus<PhysMmio>, Kernel>, VepuError> {
    kprintln!("[csi] found: {}", camera_prep::survey(&PhysMmio(())));
    HeadCamera::new(Registers(PhysMmio(())), Bus::new(PhysMmio(())), Kernel)
}
