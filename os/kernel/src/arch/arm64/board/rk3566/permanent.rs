//! A MicroDuck that stays in this kernel. `/boot/makepados.mode` in slot A asks for it.
//!
//! The loader has taken slot A's only attempt before it started this kernel, so at first every reset leads to
//! the stock system in slot B, and one comes by itself after [`super::microduck::HEALTH_SECS`]. Once the robot
//! is on the network, has its key and knows where a new image would go, [`Duty::online`] gives slot A its next
//! attempt and only then lifts that deadline. From then on `wifi_ota` serves, and the face button held for 3 s
//! takes the attempt away again and resets.
//!
//! Only then the motion core starts too, with torque off, and obeys the driver on the Wi-Fi. This thread has the
//! one end that commands it, for the whole boot. It takes the torque away ahead of a new image, of a new start
//! of the Wi-Fi chip and of a reset, which the servos' torque would outlive.
//!
//! What the driver says comes out of the robot's speaker, see `live_speaker`, and a driver that listens hears what the
//! robot hears, see `live_mic`. Both are off ahead of an image and a reset too. So is the encoder of the pictures
//! that the driver asks for, see `vepu_stream`.
//!
//! All of it runs on one thread off the boot core, whose tick alone feeds the watchdog.
use super::{duck_runtime, emmc_log::Reason, face_reflex_task, feed_from_boot_core, headless, irq_line, live_mic::{self, LiveAudio}, live_speaker, mark_trial_verified, probe_wifi, sdio, service_core, soc_temp_mc, vepu_stream::{self, LiveVepuStream}, wdog::Armed, wifi_net::Service,
    wifi_ota::{boot_nonce, Board, Exit, InstallOutcome, Live, Ota, Status, ANSWER_BYTES, KEY_BYTES, KEY_PATH, OTA_PORT}, PhysMmio, ESCAPE_TO_STOCK, LED, RT_CORE, TRIAL};
use super::super::super::{mm_heap, psci, sched_arm64, timer};
use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::Ordering;
use makepad_os_core::{hal::HalError, uboot_env::ENV_BYTES};
use microduck_runtime::{usb_net::DEFAULT_PORT, IoCore};

/// The attempt is given only with this much of the deadline left: it and its way back take less.
const CONFIRM_LEFT_NS: u64 = 10_000_000_000;
/// How often the attempt is taken away before the reset comes anyway.
const STOCK_TRIES: u32 = 3;
/// Between two starts of the Wi-Fi chip, doubled each time the last one was soon over in a boot that stays.
const PAUSE_NS: u64 = 2_000_000_000;
const MOST_PAUSE_NS: u64 = 60_000_000_000;
/// The Wi-Fi chip is without power for at least this long ahead of a reset. The loader may pull its pads up.
const DISCHARGE_US: u64 = 500_000;

/// The eMMC and the sensors behind `wifi_ota`.
struct Robot {
    armed: Armed,
    /// Room for the loader's environment.
    env: Box<[u8; ENV_BYTES]>,
    slot_ready: bool,
}

impl Board for Robot {
    fn now_ns(&mut self) -> u64 { timer::monotonic_ns() }

    fn status(&mut self) -> Status {
        Status { uptime_ms: timer::monotonic_ns() / 1_000_000, permanent: TRIAL.is_verified(), boot_a_left: headless::boot_a_left(), slot_ready: self.slot_ready, soc_temp_mc: soc_temp_mc() }
    }

    fn copy_log(&mut self, offset: u64, out: &mut [u8]) -> (u64, usize) { headless::copy_console_log(offset, out) }

    fn flash(&mut self, image: &[u8], sha256: &[u8; 32]) -> bool {
        duck_runtime::stop_motion_for("a new image");
        live_speaker::stop_for("a new image");
        live_mic::stop_for("a new image");
        vepu_stream::stop_for("a new image");
        kprintln!("[microduck] ota: writing {} bytes, BOOT_A_LEFT=0x0 meanwhile", image.len());
        let start = timer::monotonic_ns();
        let flashed = headless::flash_slot_a_image(self.armed, &mut self.env, image, sha256, feed_from_boot_core);
        kprintln!("[microduck] ota: {:?} in {} ms, boot_a_left={:?}", flashed, (timer::monotonic_ns() - start) / 1_000_000, headless::boot_a_left());
        headless::flush_boot_log(Reason::Progress);
        flashed.is_ok()
    }

    // The duck goes on with whatever it does: only its eyes change, and their own thread sees to that.
    fn start_model_install(&mut self, session_id: u32, bytes: Vec<u8>) -> bool { face_reflex_task::submit_model(session_id, bytes) }

    fn poll_model_install(&mut self, session_id: u32) -> InstallOutcome { face_reflex_task::model_outcome(session_id) }

    fn stock_next(&mut self) -> bool {
        let cleared = headless::confirm_boot_a(self.armed, 0, &mut self.env);
        if let Err(e) = &cleared { kprintln!("[microduck] BOOT_A_LEFT not cleared: {:?}", e); }
        cleared.is_ok()
    }
}

/// What this boot is for.
pub struct Duty {
    /// Once the chip has told its address, of which the nonce is made.
    ota: Option<Ota>,
    robot: Robot,
    /// The motion core had its one start, whatever came of it.
    has_motion: bool,
    exit: Option<Exit>,
}

impl Duty {
    fn new(armed: Armed) -> Result<Self, HalError> {
        let mut env = Vec::new();
        env.try_reserve_exact(ENV_BYTES).map_err(|_| HalError::OutOfMemory)?;
        env.resize(ENV_BYTES, 0);
        let env = env.into_boxed_slice().try_into().map_err(|_| HalError::OutOfMemory)?;
        Ok(Self { ota: None, robot: Robot { armed, env, slot_ready: false }, has_motion: false, exit: None })
    }

    /// The chip runs as station `mac`. The first time makes this boot's nonce.
    pub fn begin(&mut self, mac: [u8; 6]) {
        self.ota.get_or_insert_with(|| Ota::new(boot_nonce(timer::monotonic_ns(), timer::ticks(), mac, headless::boot_number())));
    }

    /// Everything that a confirmed boot has to have besides its network.
    fn prepare(&mut self) -> Result<(), &'static str> {
        let Some(ota) = &mut self.ota else { return Err("no station") };
        if !ota.has_key() {
            let mut file = [0; KEY_BYTES];
            let read = headless::slot_a_read_file(self.robot.armed, KEY_PATH, &mut file);
            let is_key = matches!(read, Ok(len) if ota.set_key(&file[..len]));
            file.fill(0);
            if !is_key {
                kprintln!("[microduck] permanent: {}: {:?}, {} bytes needed", KEY_PATH, read, KEY_BYTES);
                return Err("no key");
            }
        }
        if !self.robot.slot_ready {
            match headless::check_slot_a_image(self.robot.armed, &mut self.robot.env) {
                Ok(file) => kprintln!("[microduck] permanent: the image's file is at {:#x}, BOOT_A_LEFT={:?}", file.start(), headless::boot_a_left()),
                Err(e) => {
                    kprintln!("[microduck] permanent: no place for an image: {:?}", e);
                    return Err("no place for an image");
                }
            }
            self.robot.slot_ready = true;
        }
        Ok(())
    }

    /// Gives slot A its next attempt and lifts the deadline, or neither.
    fn confirm(&mut self) -> Result<(), &'static str> {
        self.prepare()?;
        if !TRIAL.has_left(timer::monotonic_ns(), CONFIRM_LEFT_NS) { return Err("too late"); }
        if let Err(e) = headless::confirm_boot_a(self.robot.armed, 1, &mut self.robot.env) {
            kprintln!("[microduck] permanent: BOOT_A_LEFT: {:?}", e);
            // It may have been written all the same.
            self.robot.stock_next();
            return Err("not confirmed");
        }
        if !mark_trial_verified() {
            self.robot.stock_next();
            return Err("too late");
        }
        Ok(())
    }
}

impl Service for Duty {
    fn online(&mut self, live: &Live) -> bool {
        if !TRIAL.is_verified() {
            if let Err(why) = self.confirm() {
                kprintln!("[microduck] permanent=no: {}", why);
                headless::flush_boot_log(Reason::Progress);
                return false;
            }
        }
        let [a, b, c, d] = live.ip;
        kprintln!("[microduck] permanent=online ip={}.{}.{}.{} boot_a_left={} ota_port={} duck_port={}", a, b, c, d, headless::boot_a_left().unwrap_or(u8::MAX), OTA_PORT, DEFAULT_PORT);
        headless::flush_boot_log(Reason::Progress);
        if !core::mem::replace(&mut self.has_motion, true) { duck_runtime::load_motion(self.robot.armed); }
        true
    }

    fn datagram(&mut self, live: &Live, payload: &[u8], out: &mut [u8; ANSWER_BYTES]) -> Option<usize> {
        self.ota.as_mut()?.on_datagram(live, payload, &mut self.robot, out)
    }

    fn is_over(&mut self, now_ns: u64) -> bool {
        if self.exit.is_none() && ESCAPE_TO_STOCK.load(Ordering::Acquire) {
            let is_cleared = (0..STOCK_TRIES).any(|_| self.robot.stock_next());
            kprintln!("[microduck] escape=face_button_stock_reboot -> BOOT_A_LEFT={}, resetting to slot {}", if is_cleared { "0x0 confirmed" } else { "NOT CLEARED" }, if is_cleared { "B" } else { "A again" });
            self.exit = Some(Exit::Stock);
        }
        if self.exit.is_none() { self.exit = self.ota.as_mut().and_then(|ota| ota.poll(now_ns)); }
        self.exit.is_some()
    }

    fn end_ns(&self) -> Option<u64> { self.ota.as_ref()?.exit_ns() }
}

/// What the thread has: the robot's control, the end that commands the duck, its voice and ears and its pictures.
pub struct Job {
    pub duty: Duty,
    pub io: IoCore<'static>,
    pub audio: LiveAudio,
    pub film: LiveVepuStream,
}

/// Starts the thread, once the other cores run. Without it the deadline sends the robot back to slot B.
pub fn start(armed: Armed) -> Result<(), HalError> {
    // Not on the core that the servo loop takes for itself.
    let core = psci::online_cpus().find(|&core| core > RT_CORE).ok_or(HalError::Unsupported)?;
    let job = Box::into_raw(mm_heap::try_box(Job { duty: Duty::new(armed)?, io: duck_runtime::connect()?, audio: LiveAudio { speaker: live_speaker::start(service_core()), mic: live_mic::start(service_core()) }, film: vepu_stream::start(service_core()) }).map_err(|_| HalError::OutOfMemory)?);
    if sched_arm64::spawn_kernel_thread(wifi_main, job.cast(), Some(core)).is_none() {
        // SAFETY: no thread took ownership.
        drop(unsafe { Box::from_raw(job) });
        return Err(HalError::OutOfMemory);
    }
    Ok(())
}

extern "C" fn wifi_main(arg: *mut u8) {
    // SAFETY: `start` gave this thread the box.
    let mut job = unsafe { Box::from_raw(arg.cast::<Job>()) };
    let (armed, mut pause_ns, mut failed) = (job.duty.robot.armed, PAUSE_NS, 0u32);
    while !job.duty.is_over(timer::monotonic_ns()) {
        let began = timer::monotonic_ns();
        // The chip loses its power at each start, and with it the driver.
        duck_runtime::stop_motion_for("the Wi-Fi chip's start");
        probe_wifi(PhysMmio(()), armed, sdio::power_off_ms(failed), Some(&mut *job));
        let now = timer::monotonic_ns();
        if now.saturating_sub(began) > MOST_PAUSE_NS { (pause_ns, failed) = (PAUSE_NS, 0); } else { failed = failed.saturating_add(1); }
        // The face button wakes this thread, as each step of the motion core does. Nothing else ends the boot but
        // what was settled before.
        let until = job.duty.end_ns().unwrap_or(u64::MAX).min(now + pause_ns);
        while !job.duty.is_over(timer::monotonic_ns()) {
            let left = until.saturating_sub(timer::monotonic_ns());
            if left == 0 { break; }
            irq_line::SDMMC1.sleep(left);
        }
        // Before the attempt is given, the deadline runs: a long pause would use it up.
        pause_ns = if TRIAL.is_verified() { (pause_ns * 2).min(MOST_PAUSE_NS) } else { PAUSE_NS };
    }
    duck_runtime::stop_motion_for("a reset");
    live_speaker::stop_for("a reset");
    live_mic::stop_for("a reset");
    vepu_stream::stop_for("a reset");
    // Which slot comes next is settled.
    kprintln!("[microduck] permanent: resetting, exit={:?} boot_a_left={:?}", job.duty.exit, headless::boot_a_left());
    if let Some(head) = LED.lock().as_mut() { let _ = head.darken_face(); }
    headless::flush_boot_log(Reason::Progress);
    headless::close_boot_log();
    timer::delay_us(DISCHARGE_US);
    let _guard = sched_arm64::defer_preemption();
    // The UART's FIFO holds 64 bytes, 0.5 ms.
    timer::delay_us(1_000);
    psci::system_reset();
}
