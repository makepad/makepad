//! The MicroDuck's runtime on its board, behind the `board-microduck` feature. `microduck_runtime`
//! holds the logic; here are its devices and its two threads.
//!
//! - [`start_io`], core 0: the USB-C port as an Ethernet interface with `DuckLinkV2` over UDP and a
//!   serial console. It runs during the boot trial too: it writes the USB controller and its clocks and
//!   pins, and no storage.
//! - [`start_motion`], core 1: the servos, as `duck_setup` describes them. It refuses during a trial. Only a
//!   boot that stays calls it, by way of [`load_motion`], and there the duck is driven over Wi-Fi: the one
//!   end of the bridge that commands it is `permanent`'s, and the USB port's link refuses motion.
//!
//! The speaker and the microphones belong to the one that is driven over Wi-Fi, see `live_speaker` and `live_mic`:
//! the USB port's link has no sound, and both refuse pictures from the camera driver.
use super::{alloc_pinned_dma, duck_setup, emmc_log::{Fault, Reason}, face_reflex_task, face_button::{Debounce, FaceButton}, head_bus::HeadBus, headless, irq_line, policy_check::ROOM,
    rt_board::{FaceBoard, ServoUart}, rt_servo::Cadence, service_core, thermal_fan, wdog::Armed, wiring, PhysMmio, LED, RT_CORE,
    RT_HEARTBEAT, RT_STARTED, TRIAL};
use super::super::super::{mm_heap, psci, sched_arm64, timer, Arm64, RacyCell};
use alloc::{boxed::Box, vec::Vec};
use core::{arch::asm, fmt, ptr, sync::atomic::{AtomicBool, AtomicU32, Ordering}};
use duck_ctl::{config::ConfigError, Config, DxlBodyImu, ServoMap};
use dxl2::{BusConfig, DxlBus};
use makepad_os_core::{drv::{Clock, DmaMem, Mmio}, elf::ElfTlsInfo, hal::HalError, lockdep::rank, rt::{RtThreadConfig, SmtPolicy}, sync::RankedIrqSpinLock};
use makepad_os_rk3399_soc::mmio::MmioSpace;
use microduck_runtime::{runtime, Bridge, IoCore, IoEnd, LoadError, MotionBoard, MotionCore, MotionEnd, NetConfig, NoAudio, NoCamera, PolicyStore, Reconnect,
    Senses, Stopper, UdpLink};
use usb_dwc3_gadget::{dwc3::mask_events, GadgetDma, Identity, News, PortWatch, Queues, UsbGadget, DMA_BYTES};

/// The boot core also ticks, feeds the watchdog and keeps the console: all of it is short.
const IO_CORE: usize = 0;
/// The longest wait for the port while it is on the bus. Its interrupt ends one at once; this is for one that
/// does not come.
const LOOK_NS: u64 = 15_000_000;
/// Between two looks at a port that no thread may sleep on: the kernel has failed.
const POLL_NS: u64 = 1_000_000;
/// The number that the USB addresses are made of. The chip's own is not read yet, so two robots
/// cannot share a host.
const UNIT: u64 = 1;

/// The USB controller has one owner for good, so a boot gets one try.
static IO_STARTED: AtomicBool = AtomicBool::new(false);
/// The USB port's driver commands the duck, and waits for what the motion core has to tell.
static IO_DRIVES: AtomicBool = AtomicBool::new(false);
/// The USB port's queues, half as large as a thread's stack: whoever set `IO_STARTED` has them.
static QUEUES: RacyCell<Queues> = RacyCell::new(Queues::new());
/// The motion core's end of the bridge, until `start_motion` takes it.
static MOTION_END: RankedIrqSpinLock<Option<MotionEnd<'static>>, Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);
/// Stops the motion core, once there is one.
static STOPPER: RankedIrqSpinLock<Option<Stopper<'static>>, Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);

const _: () = assert!(runtime::CRITICAL_MC == thermal_fan::CRITICAL_MC && runtime::COOLED_MC == thermal_fan::COOLED_MC);

fn now_us() -> u64 { timer::monotonic_ns() / 1000 }

/// Sleeps: nothing wakes this word, only the time passes.
pub(super) fn sleep(ns: u64) {
    let end = timer::monotonic_ns().saturating_add(ns);
    loop {
        let left = end.saturating_sub(timer::monotonic_ns());
        if left == 0 { return; }
        sched_arm64::futex_wait(AtomicU32::new(0).as_ptr(), 0, i64::try_from(left).unwrap_or(i64::MAX));
    }
}

// ---- USB ----

/// The OTG controller at 0xfcc00000. The gadget driver reads and writes whole words.
struct OtgRegs;

impl OtgRegs {
    const BASE: u64 = 0xfcc0_0000;
}

impl Mmio for OtgRegs {
    fn r8(&self, off: u32) -> u8 { (self.r32(off & !3) >> (8 * (off & 3))) as u8 }
    fn r16(&self, off: u32) -> u16 { (self.r32(off & !3) >> (8 * (off & 2))) as u16 }
    fn r32(&self, off: u32) -> u32 { PhysMmio(()).read32(Self::BASE + u64::from(off)) }
    fn w8(&self, off: u32, _: u8) { panic!("a byte written to DWC3 register {off:#x}") }
    fn w16(&self, off: u32, _: u16) { panic!("a half word written to DWC3 register {off:#x}") }
    fn w32(&self, off: u32, v: u32) { PhysMmio(()).write32(Self::BASE + u64::from(off), v) }
}

struct IoClock;
impl Clock for IoClock {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn wait(&self, ns: u64) { if ns < 1_000_000 { timer::delay_us(ns.div_ceil(1000)) } else { sleep(ns) } }
}

/// Uncached memory that the controller reads and writes. It is the kernel's for good: it comes pinned
/// in the PAL's list, and nothing here ever takes that pin back.
struct OtgMemory { va: u64, pa: u64 }

impl OtgMemory {
    fn alloc() -> Option<Self> {
        alloc_pinned_dma(DMA_BYTES).map(|(va, pa)| Self { va, pa })
    }

    fn at<T>(&self, off: usize, len: usize) -> *mut T {
        assert!(off.checked_add(len).is_some_and(|end| end <= DMA_BYTES), "{off:#x} + {len:#x} is outside the USB memory");
        (self.va as usize + off) as *mut T
    }
}

// SAFETY (all accesses): `at` admits only what lies inside this mapping. The pin keeps it mapped and its
// frames allocated until the kernel ends, so it outlives this value, the `UsbGadget` that owns it, and
// a controller that did not halt after a failed start or a lost port. One value exists for each
// mapping and is not `Clone`, so one thread at a time goes there. It is Normal memory, where any
// alignment is allowed.
impl DmaMem for OtgMemory {
    fn bus(&self) -> u64 { self.pa }
    fn len(&self) -> usize { DMA_BYTES }
    fn read(&self, off: usize, dst: &mut [u8]) { unsafe { ptr::copy_nonoverlapping(self.at::<u8>(off, dst.len()), dst.as_mut_ptr(), dst.len()) } }
    fn write(&self, off: usize, src: &[u8]) { unsafe { ptr::copy_nonoverlapping(src.as_ptr(), self.at::<u8>(off, src.len()), src.len()) } }
    fn r32(&self, off: usize) -> u32 { assert!(off % 4 == 0); unsafe { self.at::<u32>(off, 4).read_volatile() } }
    fn w32(&self, off: usize, v: u32) { assert!(off % 4 == 0); unsafe { self.at::<u32>(off, 4).write_volatile(v) } }
    fn r64(&self, off: usize) -> u64 { assert!(off % 8 == 0); unsafe { self.at::<u64>(off, 8).read_volatile() } }
    fn w64(&self, off: usize, v: u64) { assert!(off % 8 == 0); unsafe { self.at::<u64>(off, 8).write_volatile(v) } }
}

impl GadgetDma for OtgMemory {
    // SAFETY (both): barriers change no state of the program.
    fn before_doorbell(&self) { unsafe { asm!("dsb sy", options(nostack, preserves_flags)) } }
    fn after_ownership(&self) { unsafe { asm!("dsb osh", options(nostack, preserves_flags)) } }
}

// ---- Core 0 ----

struct IoJob {
    end: Option<IoEnd<'static>>,
    link: UdpLink,
    queues: &'static mut Queues,
}

fn new_bridge() -> Result<&'static mut Bridge, HalError> { Ok(Box::leak(mm_heap::try_box(Bridge::new()).map_err(|_| HalError::OutOfMemory)?)) }

/// The one end that commands the duck. The motion core gets the other when it starts.
pub fn connect() -> Result<IoCore<'static>, HalError> {
    let (end, motion) = new_bridge()?.split();
    *MOTION_END.lock() = Some(motion);
    Ok(IoCore::new(end))
}

/// Starts the link. `args` are the boot arguments, see `NetConfig::from_args`. With `drives` its driver can
/// move the duck. Otherwise somebody else does, and its bridge leads nowhere.
pub fn start_io(args: &str, drives: bool) -> Result<(), HalError> {
    let identity = Identity::development(UNIT);
    let net = NetConfig::from_args(identity.macs.device, args).ok_or(HalError::InvalidArg)?;
    if IO_STARTED.swap(true, Ordering::AcqRel) { return Err(HalError::Unsupported); }
    let (end, motion) = new_bridge()?.split();
    // SAFETY: `IO_STARTED` lets one caller get here in a boot, and nothing else names `QUEUES`.
    let queues = unsafe { &mut *QUEUES.get() };
    let job = mm_heap::try_box(IoJob { end: Some(end), link: UdpLink::new(net), queues }).map_err(|_| HalError::OutOfMemory)?;
    let [a, b, c, d] = net.local().ip;
    kprintln!("[microduck] link: UDP {}.{}.{}.{} port {}", a, b, c, d, net.local().port);
    let job = Box::into_raw(job);
    if sched_arm64::spawn_kernel_thread(io_main, job.cast(), Some(IO_CORE)).is_none() {
        // SAFETY: no thread took ownership.
        drop(unsafe { Box::from_raw(job) });
        return Err(HalError::OutOfMemory);
    }
    // Only now: without the other end no motion core may start.
    if drives {
        *MOTION_END.lock() = Some(motion);
        IO_DRIVES.store(true, Ordering::Release);
    }
    Ok(())
}

/// Every poll of the port goes through here: it tells only once that it left the bus.
fn poll_port(port: &mut UsbGadget<OtgRegs, OtgMemory, IoClock>, reconnect: &mut Reconnect, now_ns: u64) {
    let answer = port.poll();
    if reconnect.polled(now_ns, answer, port.controller().running()) { kprintln!("[microduck] USB lost: {:?}", answer); }
}

/// Waits until the port has something, somebody wakes this thread or there is something else to do.
fn wait_for_port(port: &UsbGadget<OtgRegs, OtgMemory, IoClock>, reconnect: &Reconnect, watch: &PortWatch, began_ns: u64) {
    // All that was asked of the port is under way, and each transfer ends with an event.
    if port.has_work() { return; }
    let line = &irq_line::USB_OTG;
    let due = [reconnect.due_ns().unwrap_or(began_ns + LOOK_NS), watch.next_ns(port.status()).unwrap_or(u64::MAX)];
    let wait_ns = due.into_iter().min().unwrap_or(0).saturating_sub(timer::monotonic_ns());
    if wait_ns == 0 { return; }
    if !line.can_park() { return sleep(wait_ns.min(POLL_NS)); }
    // A port that left the bus reports nothing until it is connected again.
    if reconnect.due_ns().is_some() { return line.sleep(wait_ns); }
    line.park(wait_ns, || mask_events(port.controller().registers(), false), || port.has_work());
}

extern "C" fn io_main(arg: *mut u8) {
    // SAFETY: `start_io` gave this thread the box.
    let mut job = unsafe { Box::from_raw(arg.cast::<IoJob>()) };
    let IoJob { end, link, queues } = &mut *job;
    let Some(end) = end.take() else { return };
    if let Err(e) = wiring::usb_device(PhysMmio(())) { return kprintln!("[microduck] no USB link: {:?}", e); }
    let Some(memory) = OtgMemory::alloc() else { return kprintln!("[microduck] no USB link: no memory") };
    let mut port = match UsbGadget::new(OtgRegs, memory, IoClock, Identity::development(UNIT), queues) {
        Ok(port) => port,
        Err(e) => return kprintln!("[microduck] no USB link: {:?}", e),
    };
    let mut io = IoCore::new(end);
    let mut reconnect = Reconnect::new();
    let start_ns = timer::monotonic_ns();
    let mut watch = PortWatch::new(start_ns);
    loop {
        let now_ns = timer::monotonic_ns();
        if reconnect.is_due(now_ns) {
            let connected = port.connect();
            kprintln!("[microduck] USB connect: {:?}", connected);
            reconnect.tried(now_ns, connected.is_ok());
        }
        poll_port(&mut port, &mut reconnect, now_ns);
        io.poll(now_us(), &mut [&mut link.on(&mut port)], &mut NoAudio, &mut NoCamera);
        io.poll_console(now_us(), &mut port, "Wi-Fi: this kernel has no driver for it");
        // What was just queued goes out now.
        poll_port(&mut port, &mut reconnect, now_ns);
        match watch.polled(now_ns, port.status()) {
            Some(News::Changed) => kprintln!("[microduck] usb: {}", port.report()),
            Some(News::StillUnconfigured) => kprintln!("[microduck] usb 3s: {} {:?}", port.report(), io.counters),
            None => {}
        }
        wait_for_port(&port, &reconnect, &watch, now_ns);
    }
}

// ---- Core 1 ----

// The steps of the setup are `inline(never)`: in one frame their large values would all lie on the loader's
// stack at once, also while the card is read.

/// The face board as the runtime sees it.
struct DuckBoard {
    face: FaceBoard<PhysMmio>,
    button: Debounce,
}

impl DuckBoard {
    /// The loop does not start after all: the boot core goes on blinking the LED.
    fn give_led_back(self) { *LED.lock() = Some(self.face.head); }
}

impl MotionBoard for DuckBoard {
    fn sense(&mut self, now_us: u64) -> Senses {
        let now_ns = now_us.saturating_mul(1000);
        self.button.sample(self.face.button.is_down(), now_ns);
        Senses { button_down: self.button.is_pressed(), soc_temp_mc: thermal_fan::soc_temp_mc(&self.face.io) }
    }
}

type Motion = MotionCore<'static, ServoUart<PhysMmio>, DxlBodyImu, DuckBoard>;

struct MotionJob {
    cadence: Cadence,
    duck: Motion,
}

/// The loader makes it on its 64 KiB stack, which holds a few copies of it on the way to the heap.
const _: () = assert!(size_of::<MotionJob>() <= 4 << 10);

/// The robot, see `duck_setup`.
pub struct MotionSetup {
    pub map: ServoMap,
    pub config: Config,
    /// Its write policy does not count: [`MotionCore`] never lets a broadcast write onto this bus.
    pub bus: BusConfig,
    pub imu: DxlBodyImu,
    pub policies: &'static PolicyStore<'static>,
}

/// Stops the duck in the motion core's next step.
pub fn stop_motion() {
    if let Some(stopper) = *STOPPER.lock() { stopper.stop(); }
}

/// No motion core runs, or it has carried out every stop and all servos confirmed that their torque is off.
pub fn motion_is_off() -> bool { !RT_STARTED.load(Ordering::Acquire) || STOPPER.lock().is_some_and(|stopper| stopper.is_off()) }

/// Takes the torque away ahead of `what`, which goes on even if a servo does not confirm it in time: by then
/// that one has heard no goal for longer than its own watchdog waits. Only for the thread that has the
/// commanding end, as nobody else can turn torque on again meanwhile.
pub fn stop_motion_for(what: &str) {
    if !RT_STARTED.load(Ordering::Acquire) { return; }
    let start = timer::monotonic_ns();
    stop_motion();
    let is_off = duck_setup::wait_until_off(motion_is_off, timer::monotonic_ns, sleep);
    kprintln!("[microduck] motion: stopped for {}: torque off confirmed={} in {} ms", what, is_off, timer::monotonic_ns().saturating_sub(start) / 1_000_000);
}

/// Why there is no motion, or not this policy.
enum NoMotion {
    Memory,
    File(Fault),
    Refused(LoadError),
    Map(ConfigError),
    Start(HalError),
}

impl fmt::Display for NoMotion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str("no memory"),
            Self::File(e) => write!(f, "file: {e:?}"),
            Self::Refused(e) => write!(f, "refused: {e:?}"),
            Self::Map(e) => write!(f, "servo map: {e:?}"),
            Self::Start(e) => write!(f, "start: {e:?}"),
        }
    }
}

/// Reads the stock policies and starts the motion core, on a thread of its own: the cable-free link must not
/// wait for the card, and goes on whatever comes of this.
pub fn load_motion(armed: Armed) {
    let spawned = mm_heap::try_box(armed).ok().and_then(|armed| {
        let armed = Box::into_raw(armed);
        let spawned = sched_arm64::spawn_kernel_thread(motion_loader, armed.cast(), service_core());
        // SAFETY: no thread took ownership.
        if spawned.is_none() { drop(unsafe { Box::from_raw(armed) }); }
        spawned
    });
    if spawned.is_none() { kprintln!("[microduck] motion: failed: no thread"); }
}

extern "C" fn motion_loader(arg: *mut u8) {
    // SAFETY: `load_motion` gave this thread the box.
    let armed = *unsafe { Box::from_raw(arg.cast::<Armed>()) };
    let start = timer::monotonic_ns();
    match set_up_motion(armed) {
        Ok(policies) => {
            // The first step takes the torque that the system before may have left on.
            let is_off = duck_setup::wait_until_off(motion_is_off, timer::monotonic_ns, sleep);
            kprintln!("[microduck] motion: started (policies={} pwm={} torque off confirmed={}) in {} ms", policies, duck_setup::config().goal_pwm, is_off,
                timer::monotonic_ns().saturating_sub(start) / 1_000_000);
        }
        Err(e) => kprintln!("[microduck] motion: failed: {}", e),
    }
    headless::flush_boot_log(Reason::Progress);
}

/// The policies' place for good.
#[inline(never)]
fn new_policies() -> Result<&'static mut PolicyStore<'static>, NoMotion> {
    mm_heap::try_box(PolicyStore::new(&mut [])).map(Box::leak).map_err(|_| NoMotion::Memory)
}

/// Returns how many policy files the duck has.
#[inline(never)]
fn set_up_motion(armed: Armed) -> Result<usize, NoMotion> {
    let map = duck_setup::servo_map().map_err(NoMotion::Map)?;
    let mut room = Vec::new();
    room.try_reserve_exact(ROOM).map_err(|_| NoMotion::Memory)?;
    room.resize(ROOM, 0);
    let (policies, mut count) = (new_policies()?, 0);
    for file in &duck_setup::POLICIES {
        match add_policy(armed, file, &mut room, policies) {
            Ok(len) => {
                count += 1;
                kprintln!("[microduck] motion: policy {} bytes={}", file.name(), len);
            }
            Err(e) if file.is_required => return Err(e),
            Err(e) => kprintln!("[microduck] motion: no policy {}: {}", file.name(), e),
        }
    }
    drop(room);
    let eyes = MOTION_END.lock().as_mut().and_then(MotionEnd::take_eyes);
    start_motion(MotionSetup { map, config: duck_setup::config(), bus: duck_setup::bus(), imu: duck_setup::body_imu(), policies }).map_err(NoMotion::Start)?;
    if let Some(eyes) = eyes { face_reflex_task::start(eyes, armed); }
    Ok(count)
}

/// Returns the file's size. What it holds stays in memory for good.
#[inline(never)]
fn add_policy(armed: Armed, file: &duck_setup::PolicyFile, room: &mut [u8], policies: &mut PolicyStore<'static>) -> Result<usize, NoMotion> {
    let len = headless::stock_read_file(armed, file.path, room).map_err(NoMotion::File)?;
    // Refused before it gets memory for good.
    PolicyStore::check(&room[..len]).map_err(NoMotion::Refused)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| NoMotion::Memory)?;
    bytes.extend_from_slice(&room[..len]);
    let bytes: &'static [u8] = Vec::leak(bytes);
    for &slot in file.slots { policies.add(slot, file.name(), bytes).map_err(NoMotion::Refused)?; }
    Ok(len)
}

/// Gives core 1 to the servos for good, with torque off. Never during a boot trial. Once it runs,
/// the watchdog is only fed while it does. Core 1 has room for this or for `start_rt_servo`.
#[inline(never)]
pub fn start_motion(setup: MotionSetup) -> Result<(), HalError> {
    if !TRIAL.is_verified() || !psci::is_online(RT_CORE) { return Err(HalError::Unsupported); }
    if RT_STARTED.swap(true, Ordering::AcqRel) { return Err(HalError::Unsupported); }
    let started = take_core(setup);
    if started.is_err() {
        // Nothing runs there, so nothing has to be stopped ahead of a reset.
        *STOPPER.lock() = None;
        RT_STARTED.store(false, Ordering::Release);
    }
    started
}

#[inline(never)]
fn take_core(setup: MotionSetup) -> Result<(), HalError> {
    let io = PhysMmio(());
    let end = MOTION_END.lock().take().ok_or(HalError::Unsupported)?;
    let button = FaceButton::open(io).map_err(|_| HalError::Io)?;
    let serial = ServoUart::open(io).map_err(|_| HalError::Io)?;
    let job = mm_heap::try_room::<MotionJob>().ok_or(HalError::OutOfMemory)?;
    // The LED's bus moves to the loop, and back on every failure from here on. `start` itself fails only
    // if there was no working heartbeat to lose.
    let heartbeat = LED.lock().take().and_then(HeadBus::into_heartbeat);
    let (head, found) = HeadBus::start(io, heartbeat).map_err(|_| HalError::Io)?;
    kprintln!("[microduck] head bus: {:?}", found);
    let board = DuckBoard { face: FaceBoard { io, button, head }, button: Debounce::default() };
    let stopper = end.stopper();
    let mut job = match MotionCore::new(DxlBus::new(serial, setup.bus), setup.map, setup.config, setup.imu, board, end) {
        Ok(duck) => Box::write(job, MotionJob { cadence: Cadence::new(timer::monotonic_ns()), duck }),
        Err((e, board)) => {
            kprintln!("[microduck] motion refused: {:?}", e);
            board.give_led_back();
            return Err(HalError::InvalidArg);
        }
    };
    if setup.policies.install(job.duck.duck()).is_err() {
        job.duck.into_board().give_led_back();
        return Err(HalError::InvalidArg);
    }
    let job = Box::into_raw(job);
    *STOPPER.lock() = Some(stopper);
    RT_HEARTBEAT.beat(timer::monotonic_ns());
    // No thread budget: a loop that hangs stops the watchdog's feeding, and the servos' own
    // watchdogs stop them long before.
    let thread = RtThreadConfig { core_hint: RT_CORE as u32, ..RtThreadConfig::new(SmtPolicy::AllowOsSibling) };
    if sched_arm64::spawn_rt_taking(&thread, motion_main, job.cast(), &ElfTlsInfo::NONE).is_none() {
        RT_HEARTBEAT.cancel();
        // SAFETY: no thread took ownership.
        let job = unsafe { Box::from_raw(job) };
        job.duck.into_board().give_led_back();
        return Err(HalError::OutOfMemory);
    }
    Ok(())
}

extern "C" fn motion_main(arg: *mut u8) {
    // SAFETY: `take_core` gave this thread the box.
    let mut job = unsafe { Box::from_raw(arg.cast::<MotionJob>()) };
    let MotionJob { cadence, duck } = &mut *job;
    *cadence = Cadence::new(timer::monotonic_ns());
    loop {
        // The core has nothing else to do, and a wait for an event would add its wake-up to the jitter.
        while !cadence.is_due(timer::monotonic_ns()) { core::hint::spin_loop(); }
        let now = timer::monotonic_ns();
        cadence.begin(now);
        RT_HEARTBEAT.beat(now);
        duck.tick(now_us);
        cadence.end(timer::monotonic_ns());
        // The thread with the other end has a new state to send. The step is over, and most of its time left.
        irq_line::SDMMC1.wake();
        if IO_DRIVES.load(Ordering::Relaxed) { irq_line::USB_OTG.wake(); }
    }
}
