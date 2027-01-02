//! RK3566 boards with 1 GB: the Radxa ZERO 3W and the MicroDuck robot's face board V1.0. Hardware
//! contracts: rk3566.rk3566-soc-io-map and rk3566.microduck-face-board-v1 in os/docs/hw.
//!
//! The first bring-up only listens to what the loader set up: it prints, checks the interrupt
//! controller, GPIO versions and power domain by reading them, and starts the cores and an
//! initrd's resident. On the ZERO 3W it writes no clock, pin or power register.
//!
//! The MicroDuck boots on trial from its spare slot: the kernel arms the watchdog first, keeps its console
//! in `ramoops`, blinks a green LED and resets into the other slot at a deadline. It writes to the
//! watchdog, I2C3 and their clocks and pins, and on the eMMC to one marked file of its own slot, the boot
//! log. It also reads the head's IMU once and the IDs of its other chips, lights one face LED dimly until
//! the trial's end and logs how the loader left the servo bus. Once the Wi-Fi chip's pads are confirmed at
//! 1.8 V, it takes the chip's power away for a moment, identifies it over SDIO and briefly enables its
//! functions 1 to 3. If that works, it starts the chip's firmware from the stock system's slot, asks it for
//! its version and listens for networks. This comes last of the checks. At the end the chip is shut down and
//! has no power. Of the NPU it logs the power, clocks and resets from their controllers, and does not
//! touch the NPU itself. It reads the temperatures, the face button and the fan's registers as the loader
//! left them. While the fan is still quiet, the speaker check below runs. The servo bus proves its clock
//! without a pad, and then each servo gets a Ping, which changes nothing in it. Then it starts the
//! temperature converter and the fan, measures its speed for 2.4 s and leaves it running. It looks up the
//! Wi-Fi firmware files in the stock system's slot, which it only reads, logs the power, clocks and resets
//! of the camera's path and asks the camera for its ID, with the same check of its pads first. The servo
//! loop of core 1 waits until the trial has ended well, and only then does the fan follow the temperature.
//! The face button held for 3 s, from the boot on or later, resets the board. The loader then starts the
//! stock system if slot A has no attempts left.
//! With the `board-microduck` feature it also plays a quiet chime twice and listens which level of the
//! amplifier's pad lets it through, which writes the codec's registers on I2C0 and no others there, tries
//! the stock system's walking policy on made-up input, and serves its USB-C port, see
//! `duck_runtime`. Over Wi-Fi it joins one of the networks saved in its own slot, and answers ARP, ping and
//! `DuckLinkV2` there until shortly before the trial's end, see `wifi_net`. If `/boot/makepados.mode` in slot A
//! says `permanent`, it leaves out the checks that only teach something about the board, and stays: see
//! `permanent`. That alone also writes its own image and the loader's `BOOT_A_LEFT`, moves the servos, see
//! `duck_runtime`, opens the microphones for whoever listens, see `live_mic`, and turns the H.264 encoder on for
//! whoever watches, see `vepu_stream`.
use super::{Arm64Board, FramebufferInfo, HalError, PteFlags, VirtioInputEvent};
use super::super::{boot_prof, boot_store, core_index, entry, irq::{self, GicV3Controller}, jit_image_load, mm_heap, mmu, pal_arm64, psci,
    raw_net, sched_arm64, store_mmap, timer, uart8250, update, Arm64, MAX_CPUS};
use self::{emmc_log::Reason, face_button::{Debounce, FaceButton, Press}, head_bus::HeadBus, mailbox::{Mailbox, Subscriber}, microduck::{Aw2023, TrialArgs}, rt_board::{FaceBoard, ServoUart},
    rt_servo::{Cadence, CommandLine, CommandSender, Heartbeat, HoldPose, RtLoop, RtServo, TELEMETRY_WORDS}, thermal_fan::Fan, wdog::Trial};
use core::{arch::asm, ptr, sync::atomic::{AtomicBool, AtomicU64, Ordering}};
use makepad_os_core::{
    abi::{reboot_mode_check, BOOT_FLAG_SAFE_MODE, REBOOT_NORMAL}, arm64::{BLOCK_2M, TIMER_PPI_INTID},
    dtb::{DtbMemRegion as Region, DtbView}, elf::ElfTlsInfo, hal::{Arch, IrqController}, lockdep::rank, rt::{RtThreadConfig, SmtPolicy}, sync::RankedIrqSpinLock,
};
use makepad_os_rk3399_soc::{mmio::MmioSpace, SocError};
use wireless::sdio::wq9201s::{boot::WqScratch, gate3::ScanEntry};
#[cfg(feature = "board-microduck")]
use wireless::sdio::wq9201s::{boot::BootFault, gate3::StaInitReport, Operational};

pub mod camera_id;
pub mod camera_prep;
pub mod cru;
#[cfg(feature = "board-microduck")]
pub mod csi_camera;
#[cfg(feature = "board-microduck")]
pub mod duck_runtime;
#[cfg(feature = "board-microduck")]
pub mod duck_setup;
pub mod emmc_log;
pub mod face_button;
#[cfg(feature = "board-microduck")]
pub mod face_reflex_task;
pub mod gic;
pub mod gpio;
pub mod head_bus;
pub mod headless;
pub mod irq_line;
#[cfg(feature = "board-microduck")]
pub mod live_mic;
#[cfg(feature = "board-microduck")]
pub mod live_speaker;
pub mod mailbox;
pub mod memory;
pub mod microduck;
pub mod npu;
#[cfg(feature = "board-microduck")]
pub mod permanent;
pub mod pinmux;
#[cfg(feature = "board-microduck")]
pub mod policy_check;
pub mod ramoops;
pub mod rt_board;
pub mod rt_servo;
pub mod sdio;
pub mod servo_probe;
#[cfg(feature = "board-microduck")]
pub mod speaker_check;
pub mod thermal_fan;
pub mod thermal_io;
#[cfg(feature = "board-microduck")]
pub mod vepu_memory;
#[cfg(feature = "board-microduck")]
pub mod vepu_stream;
pub mod wdog;
pub mod wifi_firmware;
#[cfg(feature = "board-microduck")]
pub mod wifi_net;
#[cfg(feature = "board-microduck")]
pub mod wifi_ota;
#[cfg(feature = "board-microduck")]
pub mod wifi_pmk;
pub mod wiring;

/// The console of a tree that names none, and always the MicroDuck's: its tree's aliases swap
/// UART2 and UART3, and UART3 is the servo bus.
const UART2_PA: u64 = 0xfe66_0000;

pub(in crate::arch::arm64) struct Board;

impl Arm64Board for Board {
    const LEAF: u64 = mmu::PAGE_SIZE;
    fn translate(va: u64) -> Option<u64> { mmu::translate(va) }

    fn map_frame(va: u64, pa: u64, flags: PteFlags) -> Result<(), HalError> {
        mmu::map_page_owned(va, pa, flags, true)
    }

    fn release_mmap_pages(base: u64, len: u64) -> u64 {
        let mut freed = 0;
        mmu::unmap_range_batched(base, len, |pa| { mm_heap::free_frames(pa, 0); freed += 1; });
        freed
    }

    fn release_mmap_tables(base: u64, len: u64) { mmu::prune_tables(base, len); }

    fn protect_mmap_pages(base: u64, len: u64, flags: Option<PteFlags>, retain: bool) -> Result<(), HalError> {
        if flags.is_none() && !retain {
            Self::release_mmap_pages(base, len);
            return Ok(());
        }
        mmu::protect_range_batched(base, len, flags, retain, |pa| mm_heap::free_frames(pa, 0))
    }

    fn framebuffer() -> (FramebufferInfo, u64) { Default::default() }

    fn poll_input_events(events: &mut [VirtioInputEvent], timeout_ns: i64) -> i64 {
        headless::poll_input_events(events, timeout_ns)
    }

    fn reboot(mode: u32, boot_flags: u32) -> i32 {
        if let Err(e) = reboot_mode_check(mode, boot_flags) { return e; }
        if mode != REBOOT_NORMAL { return -pal_arm64::errno(HalError::Unsupported); }
        jit_image_load::abort_preload();
        if let Err(e) = update::UpdateCaller::Responder.with_store(|store| store.flush()) {
            return -pal_arm64::errno(e);
        }
        headless::close_boot_log();
        let _guard = sched_arm64::defer_preemption();
        if super::super::core_index() == 0 { let _ = psci::park_secondaries(); }
        psci::system_reset()
    }

    fn dma_alloc(len: usize, _flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
        let (va, pa) = match alloc_dma(len, 0) {
            Ok(at) => at,
            Err(e) => return e,
        };
        // SAFETY: the PAL supplies two aligned kernel temporaries.
        unsafe { out_va.write(va); out_dma.write(pa); }
        0
    }

    fn release_dma_alias(va: u64, _pa: u64, order: usize) { mmu::unmap_dma_nc(va, Self::LEAF << order); }
}

/// Zeroed, uncached memory in the PAL's list, with its address for the CPU and for devices. The list
/// also serves apps, who free by address, so `pins` are there from the first moment on.
fn alloc_dma(len: usize, pins: u32) -> Result<(u64, u64), i32> {
    if len == 0 || len > mm_heap::PAGE << (mm_heap::MAX_ORDER - 1) { return Err(-12); }
    let order = mm_heap::order_for(len, mm_heap::PAGE);
    let Some(pa) = mm_heap::alloc_frames_below(order, memory::DRAM_LIMIT) else { return Err(-12) };
    let bytes = Board::LEAF << order;
    // SAFETY: fresh, exclusively owned contiguous frames in the direct map.
    unsafe { ptr::write_bytes(mmu::phys_to_virt(pa) as *mut u8, 0, bytes as usize) };
    let va = match mmu::map_dma_nc(pa, bytes) {
        Ok(va) => va,
        Err(e) => {
            mm_heap::free_frames(pa, order);
            return Err(-pal_arm64::errno(e));
        }
    };
    let mut list = pal_arm64::DMA.lock();
    if list.try_reserve(1).is_err() {
        drop(list);
        Board::release_dma_alias(va, pa, order);
        mm_heap::free_frames(pa, order);
        return Err(-12);
    }
    list.push(pal_arm64::DmaBuf { va, pa, order, pins });
    Ok((va, pa))
}

/// Memory that stays the kernel's: nobody can free it.
#[cfg(feature = "board-microduck")]
pub(super) fn alloc_pinned_dma(len: usize) -> Option<(u64, u64)> { alloc_dma(len, 1).ok() }

/// Registers by physical address, inside the aperture `start` maps before anything uses this.
#[derive(Clone, Copy, Debug)]
pub struct PhysMmio(());

impl PhysMmio {
    fn at(addr: u64) -> *mut u32 {
        assert!(addr % 4 == 0 && addr.wrapping_sub(memory::APERTURE.base) < memory::APERTURE.size, "{addr:#x} is no peripheral register");
        mmu::mmio_va(addr) as *mut u32
    }
}

impl MmioSpace for PhysMmio {
    // SAFETY (both): `at` admits only aligned registers of the mapped Device window.
    fn read32(&self, addr: u64) -> u32 { unsafe { Self::at(addr).read_volatile() } }
    fn write32(&self, addr: u64, value: u32) { unsafe { Self::at(addr).write_volatile(value) } }
    fn delay_us(&self, us: u64) { timer::delay_us(us); }
    fn try_delay_us(&self, us: u64) -> Result<(), SocError> { if timer::try_delay_us(us) { Ok(()) } else { Err(SocError::Timeout) } }
    fn now_us(&self) -> u64 { timer::monotonic_ns() / 1000 }
}

// The IMU, servo, SD and USB network drivers start from these. Until they land, this has the
// target's compiler check them.
const _: () = {
    let _ = (wiring::imu_bus::<PhysMmio>, wiring::servo_uart::<PhysMmio>, wiring::card_present::<PhysMmio>,
        wiring::sd_slot::<PhysMmio>, wiring::usb_hosts::<PhysMmio>, wiring::usb_device::<PhysMmio>, cru::SdSlotClock::<PhysMmio>);
    let _ = (cru::Cru::<PhysMmio>::set_i2c0_divider, cru::Cru::<PhysMmio>::sdmmc_phases, cru::Cru::<PhysMmio>::set_usb2_bus,
        gpio::Bank::<PhysMmio>::set_output, mark_trial_verified);
    // The servo loop without a policy. The MicroDuck's feature has `duck_runtime` in its place.
    let _ = (start_rt_servo, rt_servo::Config::new, RtLink::command, RtLink::telemetry, Heartbeat::seq, HeadBus::<PhysMmio>::set_face_led);
    // Only the MicroDuck's feature reads the saved networks and stays.
    let _ = (irq_line::DeviceLine::counts, <irq_line::DeviceLine as sdio::CardIrq>::sleep, headless::slot_a_read_file, headless::confirm_boot_a, headless::check_slot_a_image, headless::flash_slot_a_image::<fn()>, headless::boot_a_left,
        headless::boot_number, headless::copy_console_log, emmc_log::ImageFile::start, microduck::is_permanent, microduck::MODE_PATH, microduck::MODE_ROOM, microduck::HEALTH_SECS);
    let _ = (raw_net::init_raw_bridge, raw_net::pop_raw_tx, raw_net::push_raw_rx, raw_net::set_link_mbps);
};
// For a tether that is added or removed over USB. Until that lands, this has the target's compiler check them.
#[cfg(feature = "board-microduck")]
const _: () = {
    use wifi_pmk::{select_candidates, WifiProfile, WifiProfileList};
    let _ = (WifiProfile::new, WifiProfileList::upsert, WifiProfileList::remove, WifiProfileList::serialize, WifiProfileList::is_empty, select_candidates);
};
// The PAL's clock chip type stays checked: this board has no RK808.
const _: fn(makepad_os_rk3399_soc::i2c::I2c<PhysMmio>, Option<u64>) = pal_arm64::init_rtc;

/// The shared loader feeds the watchdog through the RK3399's registers. Only that one write
/// comes here, and it feeds this board's. Not from another core than the boot core, whose tick does it:
/// a loader at work must not hide that the boot core stands still.
pub struct SharedWatchdog;
pub fn soc_mmio() -> SharedWatchdog { SharedWatchdog }
impl MmioSpace for SharedWatchdog {
    fn read32(&self, addr: u64) -> u32 { panic!("read of RK3399 register {addr:#x}") }
    fn write32(&self, addr: u64, value: u32) {
        use makepad_os_rk3399_soc::tsadc_pwm_wdt::{WDT_BASE, WDT_CRR, WDT_KICK};
        assert_eq!((addr, value), (WDT_BASE + WDT_CRR, WDT_KICK));
        if core_index() == 0 { feed_watchdog(); }
    }
    fn delay_us(&self, us: u64) { timer::delay_us(us); }
    fn now_us(&self) -> u64 { timer::monotonic_ns() / 1000 }
}

/// The SoC's temperature in thousandths of a degree, if its sensor runs.
pub fn soc_temp_mc() -> Option<i32> { thermal_fan::soc_temp_mc(&PhysMmio(())) }
pub(in crate::arch::arm64) use boot_store::with_store as with_store_kicking;

static WATCHDOG: AtomicBool = AtomicBool::new(false);
static LAST_FEED: AtomicU64 = AtomicU64::new(0);
static TRIAL: Trial = Trial::new();
/// The MicroDuck's heartbeat and face LEDs. The boot core alone uses them, from its tick once they are
/// here.
static LED: RankedIrqSpinLock<Option<HeadBus<PhysMmio>>, Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(None);

/// The MicroDuck's fan, once the boot has started it. The boot core's tick alone uses it from then on.
static FAN: RankedIrqSpinLock<Option<Fan<PhysMmio>>, Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(None);
/// When the fan is looked after next.
static FAN_DUE: AtomicU64 = AtomicU64::new(0);
const FAN_PERIOD_NS: u64 = 1_000_000_000;
/// The temperature converter started in order. Without that the fan stays at full duty.
static CONVERTING: AtomicBool = AtomicBool::new(false);
/// The speaker's check left the codec on, or a supply changed: no audio for the rest of this boot.
#[cfg(feature = "board-microduck")]
static AUDIO_BARRED: AtomicBool = AtomicBool::new(false);
/// The MicroDuck's face button with its way back to the stock system. The boot core's tick alone uses it.
static ESCAPE: RankedIrqSpinLock<Option<(FaceButton<PhysMmio>, Debounce)>, Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(None);
/// A boot that stays has shown that it works, and the face button was held for 3 s. Its thread answers it.
#[cfg(feature = "board-microduck")]
static ESCAPE_TO_STOCK: AtomicBool = AtomicBool::new(false);
/// The servo loop's sign of life.
static RT_HEARTBEAT: Heartbeat = Heartbeat::new();
static RT_STARTED: AtomicBool = AtomicBool::new(false);

/// The kernel has shown that it works and stays up. False without a trial, or too late.
pub fn mark_trial_verified() -> bool { TRIAL.mark_verified(timer::monotonic_ns()) }

/// The console's registers, once the boot core's tick may read keys from it.
static KEYS: AtomicU64 = AtomicU64::new(0);

/// `?` on the console prints how the kernel is. Serial is this board's only screen.
fn answer_key() {
    const DATA: u64 = 0x00;
    const LINE_STATUS: u64 = 0x14;
    const RECEIVED: u32 = 1;
    let (uart, io) = (KEYS.load(Ordering::Acquire), PhysMmio(()));
    if uart == 0 || io.read32(uart + LINE_STATUS) & RECEIVED == 0 || io.read32(uart + DATA) as u8 != b'?' { return; }
    let free = mm_heap::try_free_frame_count();
    let total = mm_heap::total_frame_count();
    if let Some(free) = free {
        kprintln!("[rk3566] up {} ms, clock {} s, {} cores, {free}/{total} frames free, {} console bytes lost, first frame={} verified={}",
            timer::monotonic_ns() / 1_000_000, pal_arm64::wall_clock_secs_kernel(), psci::online_count(),
            uart8250::dropped(), pal_arm64::app_first_frame_seen(), pal_arm64::app_verified());
    } else {
        kprintln!("[rk3566] up {} ms, clock {} s, {} cores, ?/{total} frames free, {} console bytes lost, first frame={} verified={}",
            timer::monotonic_ns() / 1_000_000, pal_arm64::wall_clock_secs_kernel(), psci::online_count(),
            uart8250::dropped(), pal_arm64::app_first_frame_seen(), pal_arm64::app_verified());
    }
}

/// The boot core's tick. Feeds a running watchdog until the kernel fails or its trial is over.
pub fn heartbeat() {
    let now = timer::monotonic_ns();
    if TRIAL.expired(now) && !headless::faulted() { reset_to_stock("trial deadline expired -> flushing the logs and resetting to slot B"); }
    if !headless::faulted() && is_escape_held(now) { escape(); }
    answer_key();
    feed_watchdog();
    blink(now);
    cool(now);
}

/// The face button was held. Until a boot is verified slot A has no attempt left, and a reset is enough. After
/// that it has one, which has to go first. An interrupt cannot wait for the card, so the thread does both.
fn escape() {
    #[cfg(feature = "board-microduck")]
    if TRIAL.is_verified() {
        if !ESCAPE_TO_STOCK.swap(true, Ordering::AcqRel) {
            kprintln!("[microduck] face button held for 3 s: back to the stock system");
            irq_line::SDMMC1.wake();
        }
        return;
    }
    reset_to_stock("escape=face_button_stock_reboot, held for 3 s -> flushing the logs and resetting");
}

/// Ends this boot with `why`, for the boot core alone. Which slot comes next is the loader's choice: the
/// stock one only once slot A has no attempts left. Nothing here writes the loader's counters.
fn reset_to_stock(why: &str) -> ! {
    // The report bypasses the console's queue, which an interrupt cannot drain, and ends in
    // the reset (`headless::finish_fatal`).
    let face = LED.try_lock_untracked().and_then(|mut head| head.as_mut()?.darken_face());
    headless::trial_ended();
    uart8250::fatal(|out| {
        if let Some(dark) = face { let _ = writeln!(out, "[microduck] face LEDs off: {:?}", dark); }
        let _ = writeln!(out, "[microduck] {}", why);
    })
}

/// One look at the face button from the tick.
fn is_escape_held(now: u64) -> bool {
    ESCAPE.try_lock_untracked().is_some_and(|mut escape| escape.as_mut().is_some_and(|(button, press)| press.sample(button.is_down(), now) == Some(Press::Escape)))
}

/// Resets if the face button is held from here on for 3 s, with the green LED blinking meanwhile. If it is up,
/// this takes one look. From then on the tick watches it. A button that cannot be read never ends a boot.
fn offer_escape(io: PhysMmio) {
    let button = match FaceButton::open(io) {
        Ok(button) => button,
        Err(e) => return kprintln!("[microduck] no face button, no escape: {:?}", e),
    };
    // From the first look that finds it down. The line and the LED come after it, as part of the hold.
    let mut started = None;
    let held = face_button::boot_escape_held(io, &button, |now| {
        let led = started.get_or_insert_with(|| {
            kprintln!("[microduck] face button is down: held for 3 s it resets the board");
            Aw2023::start(io).ok()
        });
        if led.as_mut().is_some_and(|led| led.beat(now).is_err()) { *led = None; }
    });
    if held { reset_to_stock("escape=face_button_stock_reboot, held for 3 s from the boot on -> flushing the logs and resetting"); }
    if started.is_some() { kprintln!("[microduck] face button let go: the boot goes on"); }
    *ESCAPE.lock() = Some((button, Debounce::with_escape(face_button::ESCAPE_HOLD_NS)));
}

/// Starts the fan, then follows the temperature once a second. A fan that fails is given up. Before a trial is
/// verified only the boot starts it, and it never runs slower than the middle duty.
fn cool(now: u64) {
    if now < FAN_DUE.load(Ordering::Relaxed) { return; }
    FAN_DUE.store(now + FAN_PERIOD_NS, Ordering::Relaxed);
    let Some(mut fan) = FAN.try_lock_untracked() else { return };
    let is_verified = TRIAL.is_verified();
    if fan.is_none() && !is_verified { return; }
    let temp_mc = thermal_fan::cooling_temp_mc(&PhysMmio(()), CONVERTING.load(Ordering::Relaxed));
    let done = match fan.as_mut() {
        Some(fan) if is_verified => fan.update(temp_mc),
        Some(fan) => fan.hold(temp_mc),
        None => Fan::start(PhysMmio(()), temp_mc).map(|started| *fan = Some(started)),
    };
    drop(fan);
    if let Err(e) = done {
        FAN_DUE.store(u64::MAX, Ordering::Relaxed);
        kprintln!("[microduck] no fan control: {:?}", e);
    }
}

fn blink(now: u64) {
    if headless::faulted() { return; }
    let beat = LED.try_lock_untracked().and_then(|mut led| Some(led.as_mut()?.beat(now)));
    if let Some(Err(e)) = beat { kprintln!("[microduck] heartbeat stopped: {:?}", e); }
}

fn feed_watchdog() {
    let now = timer::monotonic_ns();
    if !WATCHDOG.load(Ordering::Acquire) || headless::faulted() || !TRIAL.may_feed(now) || !RT_HEARTBEAT.may_feed(now) { return; }
    if now.wrapping_sub(LAST_FEED.load(Ordering::Relaxed)) < wdog::FEED_NS { return; }
    LAST_FEED.store(now, Ordering::Relaxed);
    wdog::feed(&PhysMmio(()));
}

/// `feed_watchdog` for work that may run on any core: only the boot core's feeding shows that it still runs.
#[cfg(feature = "board-microduck")]
fn feed_from_boot_core() { if core_index() == 0 { feed_watchdog(); } }

/// When the kernel must have reset the board to be ahead of the watchdog.
fn last_reset_ns() -> u64 { wdog::last_reset_ns(LAST_FEED.load(Ordering::Relaxed)) }

/// The core the servo loop has to itself.
const RT_CORE: usize = 1;

/// The core for threads that may wait long: neither the boot core nor, while there is another, the servo loop's.
/// That one starts only on a core that no other thread is pinned to.
fn service_core() -> Option<usize> { psci::online_cpus().filter(|&core| core > RT_CORE).last().or_else(sched_arm64::off_boot_core) }

type ServoLoop = RtLoop<'static, ServoUart<PhysMmio>, HoldPose, FaceBoard<PhysMmio>>;

/// The other cores' end of the servo loop.
pub struct RtLink {
    commands: CommandSender<'static>,
    telemetry: Subscriber<'static, TELEMETRY_WORDS>,
}

impl RtLink {
    /// Replaces the last command, but never a stop. While torque is on, one must come every
    /// `rt_servo::DEADMAN_NS`.
    pub fn command(&mut self, command: &rt_servo::RtCommand) { self.commands.send(command, timer::monotonic_ns()); }
    /// What the loop reported last, once.
    pub fn telemetry(&mut self) -> Option<rt_servo::RtTelemetry> { self.telemetry.take().map(|words| rt_servo::RtTelemetry::from_words(&words)) }
}

/// Gives core 1 to the servo loop for good. It starts with torque off, and never during a boot
/// trial. Once it runs, the watchdog is only fed while it does. A boot gets one try.
pub fn start_rt_servo(config: rt_servo::Config) -> Result<RtLink, HalError> {
    if !TRIAL.is_verified() || !psci::is_online(RT_CORE) { return Err(HalError::Unsupported); }
    if RT_STARTED.swap(true, Ordering::AcqRel) { return Err(HalError::Unsupported); }
    let io = PhysMmio(());
    // Everything that can fail for want of memory or hardware comes before the core is taken.
    let commands = alloc::boxed::Box::leak(mm_heap::try_box(CommandLine::default()).map_err(|_| HalError::OutOfMemory)?);
    let telemetry = alloc::boxed::Box::leak(mm_heap::try_box(Mailbox::new()).map_err(|_| HalError::OutOfMemory)?);
    let ((command_tx, command_rx), (telemetry_tx, telemetry_rx)) = (commands.split(), telemetry.split());
    let button = FaceButton::open(io).map_err(|_| HalError::Io)?;
    let serial = ServoUart::open(io).map_err(|_| HalError::Io)?;
    let mut job = mm_heap::try_box(None::<ServoLoop>).map_err(|_| HalError::OutOfMemory)?;
    // The boot core stops blinking the LED here: its bus moves to the loop. If the loop does not
    // start after all, it goes back.
    let heartbeat = LED.lock().take().and_then(HeadBus::into_heartbeat);
    let (head, found) = HeadBus::start(io, heartbeat).map_err(|_| HalError::Io)?;
    kprintln!("[microduck] head bus: {:?}", found);
    *job = Some(RtLoop { cadence: Cadence::new(timer::monotonic_ns()), servo: RtServo::new(serial, config, HoldPose, !TRIAL.is_verified()),
        board: FaceBoard { io, button, head }, commands: command_rx, telemetry: telemetry_tx });
    let job = alloc::boxed::Box::into_raw(job);
    RT_HEARTBEAT.beat(timer::monotonic_ns());
    // No thread budget: a loop that hangs stops the watchdog's feeding, and the servos' own
    // watchdogs stop them long before.
    let thread = RtThreadConfig { core_hint: RT_CORE as u32, ..RtThreadConfig::new(SmtPolicy::AllowOsSibling) };
    if sched_arm64::spawn_rt_taking(&thread, rt_servo_main, job.cast(), &ElfTlsInfo::NONE).is_none() {
        RT_HEARTBEAT.cancel();
        // SAFETY: no thread took ownership.
        let job = unsafe { alloc::boxed::Box::from_raw(job) };
        *LED.lock() = job.map(|job| job.board.head);
        return Err(HalError::OutOfMemory);
    }
    Ok(RtLink { commands: command_tx, telemetry: telemetry_rx })
}

extern "C" fn rt_servo_main(arg: *mut u8) {
    // SAFETY: `start_rt_servo` gave this thread the box.
    let mut job = unsafe { alloc::boxed::Box::from_raw(arg.cast::<Option<ServoLoop>>()) };
    let Some(job) = job.as_mut() else { return };
    job.cadence = Cadence::new(timer::monotonic_ns());
    loop {
        // The core has nothing else to do, and a wait for an event would add its wake-up to the jitter.
        while !job.cadence.is_due(timer::monotonic_ns()) { core::hint::spin_loop(); }
        job.tick(&RT_HEARTBEAT, timer::monotonic_ns);
    }
}

/// The tree in the two identity blocks the entry code maps from its 2 MiB boundary.
fn tree(pa: u64) -> Result<DtbView<'static>, HalError> {
    let limit = ((pa & !(BLOCK_2M - 1)) + 2 * BLOCK_2M).min(memory::DRAM_LIMIT);
    if pa == 0 || pa % 8 != 0 || pa >= limit || limit - pa < 40 { return Err(HalError::InvalidArg); }
    // SAFETY: inside the identity blocks, checked above.
    let len = u32::from_be(unsafe { ((pa + 4) as *const u32).read_volatile() }) as u64;
    if !(40..=limit - pa).contains(&len) { return Err(HalError::InvalidArg); }
    // SAFETY: `memory::plan` keeps this range out of every allocator, and the identity map stays
    // until the last use of the tree.
    DtbView::parse(unsafe { core::slice::from_raw_parts(pa as *const u8, len as usize) })
}

/// The UART of `/chosen/stdout-path`, given as a path or an alias, if it is a peripheral.
fn console_pa(dtb: &DtbView) -> u64 {
    dtb.chosen_stdout_path()
        .and_then(|p| if p.starts_with('/') { Some(p) } else { dtb.top_level("aliases")?.prop(p)?.as_str() })
        .and_then(|path| dtb.find_by_path(path)?.reg_translated(0))
        .map(|(pa, _)| pa)
        .filter(|pa| pa % 0x1_0000 == 0 && pa.wrapping_sub(memory::APERTURE.base) < memory::APERTURE.size)
        .unwrap_or(UART2_PA)
}

/// What the loader names as the initrd, empty without one.
fn initrd(dtb: &DtbView) -> Region {
    dtb.chosen_initrd().map_or_else(Region::default, |(s, e)| Region { base: s, size: e.saturating_sub(s) })
}

/// Returns the RAM in bytes and the initrd.
fn install_memory(dtb: &DtbView, dtb_pa: u64, firmware: Region) -> Result<(u64, Region), HalError> {
    if dtb.memory_regions().is_empty() {
        // In the report itself: a failing kernel drops what the console still has queued.
        uart8250::fatal(|out| { let _ = writeln!(out, "[rk3566] boot failed: the loader's device tree has no memory bank"); });
    }
    let initrd = initrd(dtb);
    let plan = memory::plan(dtb, &memory::Loaded {
        kernel: Region { base: mmu::kernel_pa(), size: mmu::kernel_image_len() },
        dtb: Region { base: dtb_pa, size: dtb.total_size() as u64 },
        initrd,
        firmware,
    })?;
    for r in plan.banks.as_slice() { kprintln!("[ram] {:#x} + {} MiB", r.base, r.size >> 20); }
    for r in plan.reserved.as_slice() { kprintln!("[ram] reserved {:#x} + {:#x}", r.base, r.size); }
    if plan.reserved.is_empty() { kprintln!("[ram] the device tree reserves nothing, not even for secure firmware: check the loader"); }
    // Speculation may reach what is mapped next. Memory the tree wrongly calls free can hang here.
    headless::flush_early_boot_log(Reason::Progress);
    // Only what is free enters the direct map: a stray access to firmware's memory faults here.
    for r in plan.free.as_slice() { mmu::map_range(mmu::phys_to_virt(r.base), r.base, r.size, PteFlags::KernelRw)?; }
    mmu::mark_hhdm_ready();
    if mm_heap::init_frames(plan.free.as_slice()) == 0 { return Err(HalError::OutOfMemory); }
    if initrd.size != 0 {
        let base = initrd.base & !(mmu::PAGE_SIZE - 1);
        let end = (initrd.base + initrd.size).next_multiple_of(mmu::PAGE_SIZE);
        mmu::map_range(mmu::phys_to_virt(base), base, end - base, PteFlags::KernelRo)?;
    }
    Ok((plan.banks.total_bytes(), initrd))
}

/// Finds and checks the interrupt controller, then starts this core's interrupts and tick.
fn start_interrupts(dtb: &DtbView) -> Result<(), HalError> {
    let found = gic::Windows::from_dtb(dtb, memory::APERTURE)?;
    let frames = found.check_redistributors(&PhysMmio(()))?;
    kprintln!("[gic] distributor {:#x}, redistributors {:x?}", found.gicd, frames);
    let gic = GicV3Controller { gicd: mmu::map_mmio(found.gicd, 0x1_0000)?, gicr: mmu::map_mmio(found.gicr, found.gicr_len)?, gicr_len: found.gicr_len };
    // The architected timer lists the secure, then the non-secure physical interrupt.
    let timer = dtb.find_by_compatible("arm,armv8-timer").and_then(|node| gic::intid(&dtb.interrupts(&node).nth(1)?));
    if timer.is_some_and(|id| id != TIMER_PPI_INTID) { return Err(HalError::Unsupported); }
    irq::install_gic(&gic);
    // SAFETY: the vectors are installed, and interrupts are masked on this only running core.
    unsafe { gic.init()? };
    gic.enable(TIMER_PPI_INTID);
    irq_line::register(dtb);
    kprintln!("[gic] {} lines", gic.lines());
    Ok(())
}

/// Prints what the peripherals say about themselves. Blocks whose clock is off are not read.
fn survey(io: PhysMmio) {
    let cru = cru::Cru::new(io);
    for bank in 0..gpio::BASES.len() as u8 {
        match cru.is_enabled(cru::Block::Gpio(bank)) {
            Ok(true) => kprintln!("[gpio] bank {} ver={:#010x}{}", bank, gpio::version(&io, bank).unwrap_or(0),
                if gpio::Bank::open(io, bank).is_ok() { "" } else { ", unknown: not used" }),
            _ => kprintln!("[gpio] bank {} has its clock off", bank),
        }
    }
    for route in pinmux::ROUTES { kprintln!("[pins] {:?} connected: {}", route, route.is_connected(&io)); }
    kprintln!("[usb] PIPE power domain: {:?}", cru.check_pipe());
}

/// Keeps the console in the area the tree reserves for it. Without one the boot goes on.
fn retain_console(dtb: &DtbView, dtb_pa: u64) -> bool {
    let held = [Region { base: mmu::kernel_pa(), size: mmu::kernel_image_len() }, Region { base: dtb_pa, size: dtb.total_size() as u64 }, initrd(dtb)];
    let Some(zone) = ramoops::console_zone(dtb, &held) else { return false };
    let va = mmu::phys_to_virt(zone.base);
    if mmu::map_range(va, zone.base, zone.size, PteFlags::KernelRw).is_err() { return false; }
    // SAFETY: just mapped for good. `microduck::HELD` keeps the range from every allocator, and
    // neither the kernel, the tree, the initrd nor another reservation lies in it. This is its only
    // reference.
    headless::retain(unsafe { core::slice::from_raw_parts_mut(va as *mut u8, zone.size as usize) })
}

/// Opens the log on the eMMC, if its file is there and in order. Without one the boot goes on. The first
/// flush is the caller's.
fn start_boot_log(armed: wdog::Armed) {
    // Named first: a card that hangs the bus says no more.
    kprintln!("[emmc] looking for the boot log");
    match headless::open_boot_log(armed) {
        Ok(log) => {
            kprintln!("[emmc] boot {} logs to {} sectors at {:#x}", log.boot, log.region.count(), log.region.start());
            let setup = log.setup;
            kprintln!("[emmc] host controls {:x?}, HS_TIMING={:#x}", setup.control, setup.hs_timing);
            kprintln!("[emmc] WR_REL_SET={:#x} REL_WR_SEC_C={}, cache off: {}", setup.wr_rel_set, setup.rel_wr_sec_c,
                if log.wr_data_rel_usr() { "WR_DATA_REL_USR is set, a power cut harms no older data" }
                else { "WR_DATA_REL_USR is CLEAR, accepted for this trial only: a power cut during a write could harm older data" });
        }
        Err(e) => kprintln!("[emmc] no boot log, nothing written: {:?}", e),
    }
}

/// Reads the stock system's walking policy and runs it a few times on a duck that stands still. What it
/// answers goes to the log and to no servo.
#[cfg(feature = "board-microduck")]
fn check_policy(armed: wdog::Armed) -> Result<policy_check::Report, policy_check::Fault> {
    use policy_check::{Fault, PATH, ROOM, TRIAL_LEFT_NS};
    let mut file = alloc::vec::Vec::new();
    file.try_reserve_exact(ROOM).map_err(|_| Fault::NoMemory)?;
    file.resize(ROOM, 0);
    let mut scratch = mm_heap::try_box(duck_ctl::policy::Scratch::default()).map_err(|_| Fault::NoMemory)?;
    let now_us = || timer::monotonic_ns() / 1000;
    if !TRIAL.has_left(timer::monotonic_ns(), TRIAL_LEFT_NS) { return Err(Fault::TrialEnds); }
    let start = now_us();
    let len = headless::stock_read_file(armed, PATH, &mut file).map_err(Fault::File)?;
    let read_us = now_us().saturating_sub(start);
    // Interrupts are on again: the tick feeds the watchdog while the policy runs.
    policy_check::run(&file[..len], read_us, &mut scratch, now_us)
}

/// Identifies the Wi-Fi chip and, with the stock system's firmware and enough of the trial left, starts that
/// firmware (Gate 2) and listens on one channel (Gate 3). With the `board-microduck` feature it then joins a
/// saved network and answers there until [`sdio::TRIAL_TAIL_US`] before the trial's end. What this needs is in
/// memory only for as long as it takes: the images, the saved networks and what a scan hears. With a `duty` it
/// stays there until that is over, or the chip has to start anew. The chip is without power for `off_ms` first.
#[inline(never)]
fn probe_wifi(io: PhysMmio, armed: wdog::Armed, off_ms: u32, #[cfg(feature = "board-microduck")] mut job: Option<&mut permanent::Job>) {
    use wifi_firmware::{read_images, LoadFault, ROOM, TRIAL_LEFT_NS};
    let start = timer::monotonic_ns();
    let mut room = alloc::vec::Vec::new();
    let images = match room.try_reserve_exact(ROOM) {
        Ok(()) => {
            room.resize(ROOM, 0);
            read_images(&mut room, |path, to| headless::stock_read_file(armed, path, to))
        }
        Err(_) => Err(LoadFault::NoMemory),
    };
    let read_us = timer::monotonic_ns().saturating_sub(start) / 1000;
    // On the heap from the start: it is too large for a kernel stack.
    let scratch = mm_heap::try_room::<WqScratch<[u8; WIFI_BURST]>>().map(|mut room| {
        // SAFETY: it holds bytes alone, and any value of those is valid.
        unsafe {
            room.as_mut_ptr().write_bytes(0, 1);
            room.assume_init()
        }
    });
    let mut entries = alloc::vec::Vec::new();
    let has_entries = entries.try_reserve_exact(sdio::SCAN_ENTRIES).is_ok();
    if has_entries { entries.resize(sdio::SCAN_ENTRIES, ScanEntry::default()); }
    let now = timer::monotonic_ns();
    let end_us = (now + TRIAL.left_ns(now).unwrap_or(0)).saturating_sub(sdio::TRIAL_TAIL_US * 1000) / 1000;
    #[cfg(feature = "board-microduck")]
    let end_us = if TRIAL.is_verified() { wifi_net::FOREVER_US } else { end_us };
    let mut ready = images.and_then(|images| match scratch {
        _ if !TRIAL.has_left(now, TRIAL_LEFT_NS) => Err(LoadFault::TrialEnds),
        Some(scratch) if has_entries => Ok((images, scratch)),
        _ => Err(LoadFault::NoMemory),
    });
    kprintln!("[microduck] wifi gate2: firmware {:?}, read in {} us", ready.as_ref().map(|_| ROOM), read_us);
    headless::flush_boot_log(Reason::Progress);
    if let Err(e) = &ready { kprintln!("[microduck] wifi gate2: skipped: {:?}", e); }
    // Stored before the next step begins, in case that one hangs.
    let mut log = |line: core::fmt::Arguments<'_>| {
        kprintln!("[microduck] wifi {}", line);
        headless::flush_boot_log(Reason::Progress);
    };
    #[cfg(feature = "board-microduck")]
    let skip_dtop_shutdown = job.is_some();
    #[cfg(not(feature = "board-microduck"))]
    let skip_dtop_shutdown = false;
    #[cfg(feature = "board-microduck")]
    let mut network = ready.is_ok().then(|| WifiNetwork::load(armed, &mut log)).flatten();
    #[cfg(feature = "board-microduck")]
    let mut join = network.as_mut().map(|network| {
        move |chip: &mut Operational<'_, sdio::Rk3566SdioHost<PhysMmio>>, sta: &StaInitReport, mac: [u8; 6], scratch: &mut WqScratch<[u8]>, end_us: u64, log: &mut dyn FnMut(core::fmt::Arguments<'_>)| {
            network.run(chip, sta.vif_idx, mac, scratch, end_us, log, job.as_deref_mut())
        }
    });
    #[cfg(feature = "board-microduck")]
    let station = join.as_mut().map(|join| join as sdio::UseStation<'_, PhysMmio>);
    #[cfg(not(feature = "board-microduck"))]
    let station = None;
    let firmware = ready.as_mut().ok().map(|(images, scratch)| sdio::Firmware { images, scratch: &mut **scratch, end_us, station, entries: &mut entries, log: &mut log, skip_dtop_shutdown });
    kprintln!("[microduck] Wi-Fi SDIO probe, I/O voltage registers {:x?}, found {:?}, UART1 idle: {}, power off for {} ms",
        sdio::io_voltage_registers(&io), sdio::RadioPins::read(&io), sdio::uart1_is_idle(&io), off_ms);
    headless::flush_boot_log(Reason::Progress);
    let summary = sdio::probe_summary(io, sdio::vccio4_is_1v8, radio_is_unused, sdio::GATE0, off_ms, firmware);
    kprintln!("[microduck] Wi-Fi SDIO {}", summary);
    headless::flush_boot_log(Reason::Progress);
}

/// The buffer between the Wi-Fi chip and its driver. It has to hold all that waits in the chip at once.
const WIFI_BURST: usize = 65_536;

/// The saved networks, and the memory for joining one and answering there.
#[cfg(feature = "board-microduck")]
struct WifiNetwork {
    list: alloc::boxed::Box<wifi_pmk::WifiProfileList>,
    /// For a boot without a duty: no motion core has its other end.
    bridge: alloc::boxed::Box<microduck_runtime::Bridge>,
    entries: alloc::vec::Vec<ScanEntry>,
    frames: alloc::vec::Vec<u8>,
}

#[cfg(feature = "board-microduck")]
impl WifiNetwork {
    /// Reads the networks from this kernel's own slot. Without any, or without memory, nothing is joined.
    #[inline(never)]
    fn load(armed: wdog::Armed, log: &mut dyn FnMut(core::fmt::Arguments<'_>)) -> Option<Self> {
        let (mut file, mut entries, mut frames) = (alloc::vec::Vec::new(), alloc::vec::Vec::new(), alloc::vec::Vec::new());
        let has_room = file.try_reserve_exact(wifi_pmk::FILE_BYTES).is_ok() && entries.try_reserve_exact(wifi_net::ENTRIES).is_ok() && frames.try_reserve_exact(wifi_net::BURST).is_ok();
        let boxes = mm_heap::try_box(wifi_pmk::WifiProfileList::new()).ok().zip(mm_heap::try_box(microduck_runtime::Bridge::new()).ok());
        let Some((mut list, bridge)) = boxes.filter(|_| has_room) else {
            log(format_args!("networks: no memory"));
            return None;
        };
        file.resize(wifi_pmk::FILE_BYTES, 0);
        entries.resize(wifi_net::ENTRIES, ScanEntry::default());
        frames.resize(wifi_net::BURST, 0);
        let len = match headless::slot_a_read_file(armed, wifi_pmk::PATH, &mut file) {
            Ok(len) => len,
            Err(e) => {
                log(format_args!("networks: not read: {e:?}"));
                return None;
            }
        };
        if let Err(e) = list.read(&file[..len]) {
            log(format_args!("networks: bad list: {e:?}"));
            return None;
        }
        log(format_args!("networks_loaded={}", list.len()));
        Some(Self { list, bridge, entries, frames })
    }

    #[inline(never)]
    fn run(&mut self, chip: &mut Operational<'_, sdio::Rk3566SdioHost<PhysMmio>>, vif_idx: u8, mac: [u8; 6], scratch: &mut WqScratch<[u8]>, end_us: u64, log: &mut dyn FnMut(core::fmt::Arguments<'_>), job: Option<&mut permanent::Job>) -> Result<u8, BootFault> {
        let (mut duty, ends) = job.map(|permanent::Job { duty, io, audio, film }| (duty, (io, audio, film))).unzip();
        if let Some(duty) = &mut duty { duty.begin(mac); }
        // Without a duty this is the boot core ahead of its threads, which cannot sleep and polls.
        chip.host_mut().line = Some(&irq_line::SDMMC1);
        let service = duty.map(|duty| duty as &mut dyn wifi_net::Service);
        let setup = wifi_net::Setup { mac, vif_idx, end_us, ticks: timer::ticks, scratch, frames: wifi_net::FrameQueue::new(&mut self.frames), feed: &mut feed_from_boot_core, log, service };
        let mut wifi = wifi_net::Wifi::new(chip, setup);
        let left = match ends {
            Some((io, audio, film)) => wifi.run(&mut self.entries, &self.list, io, audio, film),
            None => wifi.run(&mut self.entries, &self.list, &mut microduck_runtime::IoCore::new(self.bridge.split().0), &mut live_mic::LiveAudio::absent(), &mut microduck_runtime::NoH264),
        };
        let (fired, missed) = irq_line::SDMMC1.counts();
        kprintln!("[microduck] sdmmc1 line: fired={} missed={}", fired, missed);
        // The chip loses its power next, which it keeps while a servo may have torque.
        duck_runtime::stop_motion_for("the end of the Wi-Fi chip's use");
        left
    }
}

/// Whether the radio may lose its power as far as this kernel goes. It has no Bluetooth driver, and no servo
/// has torque on its behalf, so nothing moves if a gamepad's or a driver's link is lost.
#[cfg(feature = "board-microduck")]
fn radio_is_unused(_: &PhysMmio) -> bool { TRIAL.begun() && duck_runtime::motion_is_off() }
#[cfg(not(feature = "board-microduck"))]
fn radio_is_unused(_: &PhysMmio) -> bool { TRIAL.begun() && !RT_STARTED.load(Ordering::Acquire) }

/// Stops this core for good and leaves the reset to the watchdog.
fn hang_for_test() -> ! {
    kprintln!("[microduck] deliberate hang for WDT0 test");
    for _ in 0..20 {
        uart8250::try_drain(4096);
        timer::delay_us(1_000);
    }
    headless::flush_boot_log(Reason::Progress);
    TRIAL.hang();
    Arm64::disable_irqs();
    loop { Arm64::halt(); }
}

/// The checks of a trial from the fan on, which only teach something about the board, and last its time on the
/// Wi-Fi.
#[inline(never)]
fn check_board(io: PhysMmio, armed: Option<wdog::Armed>) {
    let (fan, check) = thermal_fan::check(io, CONVERTING.load(Ordering::Relaxed));
    *FAN.lock() = fan;
    kprintln!("[microduck] fan check: {}", check);
    headless::flush_boot_log(Reason::Progress);
    if let Some(armed) = armed {
        // Found first: the log has the lock that the line needs too.
        let found = wifi_firmware::Found(headless::stock_files(armed, wifi_firmware::FILES));
        kprintln!("[microduck] wifi fw p6: {}", found);
        headless::flush_boot_log(Reason::Progress);
    }
    kprintln!("[microduck] camera prep: {}", camera_prep::survey(&io));
    headless::flush_boot_log(Reason::Progress);
    kprintln!("[microduck] camera id: {}", camera_id::probe(io));
    headless::flush_boot_log(Reason::Progress);
    #[cfg(feature = "board-microduck")]
    if let Some(armed) = armed {
        // First, as for the firmware: the log has the lock that the line needs too.
        let checked = policy_check::Checked(check_policy(armed));
        kprintln!("[microduck] policy p6: {}", checked);
        headless::flush_boot_log(Reason::Progress);
    }
    // Last, as it takes all the time there is. Printed and stored first, so that a bus that hangs names itself.
    kprintln!("[microduck] Wi-Fi SDIO probe, I/O voltage registers {:x?}, found {:?}, UART1 idle: {}, power off for {} ms if Bluetooth is quiet",
        sdio::io_voltage_registers(&io), sdio::RadioPins::read(&io), sdio::uart1_is_idle(&io), sdio::power_off_ms(0));
    headless::flush_boot_log(Reason::Progress);
    // Whatever the probe finds, the boot goes on.
    let Some(armed) = armed else { return };
    #[cfg(feature = "board-microduck")]
    probe_wifi(io, armed, sdio::power_off_ms(0), None);
    #[cfg(not(feature = "board-microduck"))]
    probe_wifi(io, armed, sdio::power_off_ms(0));
}

/// Whether slot A's mode file asks for a boot that stays. What cannot be read asks for nothing.
#[cfg(feature = "board-microduck")]
#[inline(never)]
fn is_permanent(armed: wdog::Armed) -> bool {
    let mut file = [0; microduck::MODE_ROOM];
    let read = headless::slot_a_read_file(armed, microduck::MODE_PATH, &mut file);
    let is_permanent = matches!(read, Ok(len) if microduck::is_permanent(&file[..len]));
    kprintln!("[microduck] mode: {}, its file: {:?}", if is_permanent { "permanent" } else { "one-shot trial" }, read);
    is_permanent
}
#[cfg(not(feature = "board-microduck"))]
fn is_permanent(_: wdog::Armed) -> bool { false }

fn start(dtb_pa: u64, kernel_pa: u64, entry_el: u64) -> Result<(), HalError> {
    mmu::init_kernel_layout(kernel_pa);
    timer::init();
    let dtb = tree(dtb_pa)?;
    if !dtb.machine_is("rockchip,rk3566") { return Err(HalError::Unsupported); }
    let window = memory::APERTURE;
    mmu::map_range(mmu::mmio_va(window.base), window.base, window.size, PteFlags::DeviceMmio)?;
    let io = PhysMmio(());
    let loader_watchdog = wdog::is_running(&io);
    // Before anything else that can hang.
    let duck = microduck::is_face_board_v1(&dtb).then(|| (wdog::arm(&io), TrialArgs::parse(dtb.chosen_bootargs().unwrap_or(""))));
    WATCHDOG.store(wdog::is_running(&io), Ordering::Release);
    let began_ns = timer::monotonic_ns();
    if let Some((_, args)) = duck {
        // Arming fed it.
        LAST_FEED.store(began_ns, Ordering::Relaxed);
        TRIAL.begin(began_ns, args.secs);
    }
    let console = if duck.is_some() { UART2_PA } else { console_pa(&dtb) };
    uart8250::init(console);
    if let Some((armed, args)) = duck {
        // First, so that it holds every line.
        let retained = retain_console(&dtb, dtb_pa);
        kprintln!("[microduck] face board V1.0, WDT0 period {:?} ms, trial of {} s, console in ramoops: {}", armed.map(wdog::Armed::period_ms), args.secs, retained);
        // Without a watchdog the eMMC is not touched. The reset is below.
        if let Ok(armed) = armed { start_boot_log(armed); }
    }
    psci::init(&dtb);
    if let Some((Err(e), _)) = duck {
        // Unprotected, a later hang would never reach the other slot. This ends in the reset.
        uart8250::fatal(|out| { let _ = writeln!(out, "[microduck] WDT0 did not arm: {:?} -> resetting to slot B", e); });
    }
    let mut stays = false;
    // As early as a reset works, so that little can go wrong ahead of it.
    if let Some((armed, _)) = duck {
        // Opening the log took its time.
        feed_watchdog();
        offer_escape(io);
        feed_watchdog();
        stays = armed.is_ok_and(is_permanent);
        if stays { TRIAL.begin(began_ns, microduck::HEALTH_SECS); }
        // No flush comes ahead of that: it would delay the first look at the button.
        headless::flush_early_boot_log(Reason::Early);
    }
    psci::register_boot_core();
    let (midr, el, events): (u64, u64, u64);
    // SAFETY: identification registers and the timer's control register, readable at EL1.
    unsafe { asm!("mrs {}, midr_el1", "mrs {}, CurrentEL", "mrs {}, cntkctl_el1", out(reg) midr, out(reg) el, out(reg) events, options(nomem, nostack)) };
    kprintln!("[rk3566] kernel at {kernel_pa:#x} + {:#x}, linked at {:#x}, tree at {dtb_pa:#x}", mmu::kernel_image_len(), entry::kernel_link_base());
    kprintln!("[rk3566] MIDR={midr:#x} MPIDR={:#x} EL{} entry_el={entry_el} PSCI {:?} timer {} Hz, CNTKCTL={events:#x}, loader watchdog running: {}",
        irq::read_mpidr(), el >> 2, psci::version(), timer::freq_hz(), loader_watchdog);
    let (ram, initrd) = install_memory(&dtb, dtb_pa, if duck.is_some() { microduck::HELD } else { Region::default() })?;
    headless::flush_early_boot_log(Reason::Progress);
    start_interrupts(&dtb)?;
    headless::flush_early_boot_log(Reason::Progress);
    sched_arm64::init_bsp();
    sched_arm64::enable_big_cores_for_os(true);
    timer::arm_tick_ms(4);
    Arm64::enable_irqs();
    survey(io);
    if duck.is_some() {
        let led = match Aw2023::start(io) {
            Ok(led) => {
                kprintln!("[microduck] green heartbeat on");
                Some(led)
            }
            Err(fault) => {
                kprintln!("[microduck] no heartbeat LED: {:?}", fault);
                None
            }
        };
        kprintln!("[microduck] I2C3 CON={:x?}", wiring::head_bus_con(io));
        // Before the tick gets the LED, and with it the bus.
        let (head, imu, ids, glow) = head_bus::probe_head(io, led);
        if let Some(mut slot) = LED.try_lock_untracked() { *slot = head; }
        kprintln!("[microduck] head IMU: {}", imu);
        kprintln!("[microduck] head I2C3 ids: {}", ids);
        kprintln!("[microduck] face LEDs: {}", glow);
        kprintln!("[microduck] servo bus UART3: {}", wiring::servo_bus_state(io));
        kprintln!("[microduck] RKNPU2: read-only, {}", npu::survey(&io));
        headless::flush_boot_log(Reason::Progress);
        kprintln!("[microduck] thermal/io: {}", thermal_io::survey(&io));
        headless::flush_boot_log(Reason::Progress);
        // Ahead of the fan, which the microphones would hear.
        #[cfg(feature = "board-microduck")]
        if !stays {
            kprintln!("[microduck] speaker check: a quiet chime with the amplifier's pad high, then low");
            headless::flush_boot_log(Reason::Progress);
            let check = speaker_check::check(io);
            kprintln!("[microduck] speaker: {}", check);
            if !check.is_sound() {
                AUDIO_BARRED.store(true, Ordering::Relaxed);
                kprintln!("[microduck] SPEAKER FAULT: stopped={:?} pmic_drift={:?}: no audio for the rest of this boot", check.stopped, check.drift());
            }
            headless::flush_boot_log(Reason::Progress);
        }
        kprintln!("[microduck] servo probe: loopback, then Ping and reads alone");
        headless::flush_boot_log(Reason::Progress);
        let servos = servo_probe::probe(io);
        kprintln!("[microduck] servo bus: {}", servos);
        headless::flush_boot_log(Reason::Progress);
        if let Some(survey) = &servos.survey {
            kprintln!("[microduck] servo eeproms: {}", servo_probe::ServoEeproms(&survey.eeproms));
            match &survey.imu {
                Ok(imu) => {
                    kprintln!("[microduck] body imu: {}", imu);
                    kprintln!("[microduck] body imu decoded: {}", imu.samples);
                }
                Err(e) => kprintln!("[microduck] body imu: no answer from ID {}: {:?}", servo_probe::BODY_IMU, e),
            }
            headless::flush_boot_log(Reason::Progress);
        }
        match thermal_fan::start_converter(&io) {
            Some(converter) => {
                CONVERTING.store(converter.started.is_ok(), Ordering::Relaxed);
                kprintln!("[microduck] tsadc: {}", converter);
            }
            None => kprintln!("[microduck] tsadc: not started, no clock or held in reset"),
        }
        headless::flush_boot_log(Reason::Progress);
        if stays {
            // Its speed is no news.
            match Fan::start(io, thermal_fan::cooling_temp_mc(&io, CONVERTING.load(Ordering::Relaxed))) {
                Ok(fan) => *FAN.lock() = Some(fan),
                Err(e) => kprintln!("[microduck] no fan: {:?}", e),
            }
        } else {
            check_board(io, duck.and_then(|(armed, _)| armed.ok()));
        }
    }
    let mut cpus = [None; MAX_CPUS];
    psci::start_secondaries(&dtb, &mut cpus);
    for cpu in cpus.iter().flatten() {
        kprintln!("[smp] cpu {} MPIDR={:#x} {:?} online={}", cpu.slot, cpu.mpidr, cpu.result, cpu.online);
        // One that comes late would still run on the identity map removed below.
        if !cpu.online { return Err(HalError::Io); }
    }
    // Without ticks nothing feeds the watchdog.
    kprintln!("[rk3566] {} ticks in {} ms", timer::ticks(), timer::monotonic_ns() / 1_000_000);
    headless::flush_boot_log(Reason::Progress);
    pal_arm64::init(ram, 1);
    KEYS.store(console, Ordering::Release);
    pal_arm64::set_boot_identity(0, 0);
    for arg in dtb.chosen_bootargs().unwrap_or("").split_ascii_whitespace() {
        if arg == "makepad.safe-mode" { pal_arm64::or_boot_flags(BOOT_FLAG_SAFE_MODE); }
        if let Some(kib) = arg.strip_prefix("store_cluster_kib=").and_then(|v| v.parse().ok()) { store_mmap::set_cluster_kib(kib); }
        if arg == "store_scrub" { store_mmap::enable_scrub(); }
    }
    #[cfg(feature = "board-microduck")]
    if let Some((armed, _)) = duck {
        if let Err(e) = duck_runtime::start_io(dtb.chosen_bootargs().unwrap_or(""), !stays) { kprintln!("[microduck] no link: {:?}", e); }
        if let Some(Err(e)) = armed.ok().filter(|_| stays).map(permanent::start) { kprintln!("[microduck] permanent=no: no thread: {:?}", e); }
    }
    boot_store::mount_ram(ram)?;
    boot_prof::mark(boot_prof::Mark::SdProbeDone);
    // SAFETY: every core has left its trampoline and the tree is not used again. These are the
    // bootstrap identity blocks, removed before any resident page is mapped.
    unsafe {
        let tables = ptr::addr_of_mut!((*mmu::BOOT_TABLES.get()).l2_lo);
        for slot in (*tables).iter_mut().flatten() {
            if *slot & 3 == 1 { ptr::write_volatile(slot, 0); }
        }
    }
    mmu::tlbi_all_el1is();
    // SAFETY: `install_memory` reserved this range and mapped it read-only for good.
    let image: &'static [u8] = if initrd.size == 0 { &[] } else {
        unsafe { core::slice::from_raw_parts(mmu::phys_to_virt(initrd.base) as *const u8, initrd.size as usize) }
    };
    headless::flush_boot_log(Reason::Progress);
    // Before the loader's thread starts, so that nothing else runs meanwhile.
    if duck.is_some_and(|(_, args)| args.hang) { hang_for_test(); }
    // A loader's Linux initramfs is no resident, and must not hide the Store's.
    let source = if jit_image_load::parse_jit_elf(image).is_ok() { Launch::Initrd(image) } else {
        stored_launch()
    };
    let arg = alloc::boxed::Box::into_raw(mm_heap::try_box(source).map_err(|_| HalError::OutOfMemory)?);
    if sched_arm64::spawn_kernel_thread(launch, arg.cast(), service_core()).is_none() {
        // SAFETY: no thread took ownership.
        unsafe { drop(alloc::boxed::Box::from_raw(arg)); }
        return Err(HalError::OutOfMemory);
    }
    // The last this core says before it idles.
    kprintln!("[rk3566] {} ticks in {} ms, the boot core idles from here on", timer::ticks(), timer::monotonic_ns() / 1_000_000);
    headless::flush_boot_log(Reason::Progress);
    Ok(())
}

enum Launch {
    Initrd(&'static [u8]),
    /// The resident's key, and its image on the way in.
    Store(&'static [u8], Option<jit_image_load::Preload>),
}

fn stored_launch() -> Launch {
    let key = jit_image_load::stored_resident();
    Launch::Store(key, jit_image_load::spawn_preload(key))
}

extern "C" fn launch(arg: *mut u8) {
    // SAFETY: `start` gave this thread the box.
    let source = unsafe { alloc::boxed::Box::from_raw(arg.cast::<Launch>()) };
    let splash = jit_image_load::Splash::Boot;
    let result = match *source {
        Launch::Initrd(elf) => jit_image_load::start_jit_host_from_bytes(elf, [0; 32], "initrd", splash),
        Launch::Store(key, Some(loader)) => loader.finish().and_then(|elf| jit_image_load::start_jit_host(&elf, core::str::from_utf8(key).unwrap_or("the store"), splash)),
        Launch::Store(key, None) => pal_arm64::start_jit_host_from_store(key, splash),
    };
    // Without a resident the kernel stays up for the serial console.
    if let Err(e) = &result { kprintln!("[rk3566] no resident runs: {}", e); }
    headless::flush_boot_log(Reason::Progress);
    if result.is_err() { report_trial(); }
}

/// Logs how the boot core is until the trial ends, for a trial that nothing else would say more of.
/// Its tick feeds the watchdog and ends the trial, so a log without the end shows whether it stood still.
fn report_trial() {
    const PERIOD_NS: i64 = 4_000_000_000;
    while TRIAL.begun() && !TRIAL.is_verified() && !headless::faulted() {
        headless::poll_input_events(&mut [], PERIOD_NS);
        // The activity ends its own line.
        uart8250::print(format_args!("[rk3566] up {} ms, {} ticks, idle_empty by core {:?}, boot core {}", timer::monotonic_ns() / 1_000_000, timer::ticks(),
            core::fmt::from_fn(|f| f.debug_list().entries(sched_arm64::idle_empty_by_core()).finish()),
            core::fmt::from_fn(|f| sched_arm64::boot_core_activity(f))));
        headless::flush_boot_log(Reason::Progress);
    }
}

/// `entry_el` is the exception level the loader entered at.
pub fn boot(dtb_pa: u64, kernel_pa: u64, entry_el: u64) -> ! {
    if let Err(e) = start(dtb_pa, kernel_pa, entry_el) {
        uart8250::fatal(|out| {
            let _ = writeln!(out, "[rk3566] boot failed: {:?}", e);
            let mut threads = [0; 2048];
            let n = sched_arm64::dump_threads_to(&mut threads);
            let _ = out.write_str(core::str::from_utf8(&threads[..n]).unwrap_or(""));
        });
    }
    sched_arm64::idle_loop()
}
