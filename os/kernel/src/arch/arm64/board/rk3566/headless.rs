//! What the shared PAL, loader and console ask of a board's display, PCI devices and retained
//! log. These boards have no display or PCI devices, and only the MicroDuck retains its log:
//! in DRAM and on its eMMC.
use super::{emmc_log::{self, Access, EmmcLog, Fault, ImageFile, Latch, Opened, Reason, Sizes}, irq_line::EMMC, ramoops::{Recent, Zone}, wdog::Armed, PhysMmio};
use crate::arch::arm64::{boot_prof, irq, mmu, psci, sched_arm64::{self, KMutex, KMutexGuard}, timer, uart8250, Arm64};
use core::{ops::{Deref, DerefMut}, sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering}};
use makepad_os_core::{abi::{PciDeviceDesc, VirtioInputEvent}, hal::Arch, lockdep::rank, safe_hw::poll_bounded, sync::{RankedIrqGuard, RankedIrqSpinLock, UntrackedIrqGuard}, uboot_env::ENV_BYTES};
use makepad_os_rk3399_soc::{mmio::MmioSpace, SocError};

/// Set once the kernel stops, to why.
static FATAL: Latch = Latch::new();
/// The boot core stops because the trial is over. It alone sets this, on its way into the report.
static TRIAL_ENDED: AtomicBool = AtomicBool::new(false);
/// The retained console, once `retain` has it.
static RAMOOPS: RankedIrqSpinLock<Option<Zone<'static>>, Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(None);
/// The core that held `RAMOOPS` when the kernel failed never gave it back.
static RAMOOPS_LOST: AtomicBool = AtomicBool::new(false);
/// The boot log on the eMMC, once `open_boot_log` has it: the text that waits, and where it goes. While the
/// kernel runs, nobody uses the card with this lock, as every line of the console needs it: that is what `CARD`
/// is for.
static BOOT_LOG: RankedIrqSpinLock<EmmcLog<CardIo>, Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(EmmcLog::new());
static CARD: CardLock = CardLock::new();
/// The console's newest text, for a reader over the network.
static RECENT: RankedIrqSpinLock<Recent, Arm64, { rank::UART_HW }> = RankedIrqSpinLock::new(Recent::new());
/// The loader's `BOOT_A_LEFT` as it was last seen on the card.
static BOOT_A_LEFT: AtomicU8 = AtomicU8::new(UNKNOWN);
const UNKNOWN: u8 = u8::MAX;
/// This boot's number in the log, 0 without one.
static BOOT: AtomicU32 = AtomicU32::new(0);
static BOOT_LOG_LOST: AtomicBool = AtomicBool::new(false);
/// The same for its text alone, which needs no card.
static BOOT_TEXT_LOST: AtomicBool = AtomicBool::new(false);
/// The board is about to reset: nobody waits for `BOOT_LOG` without a time limit any more.
static BOOT_LOG_CLOSED: AtomicBool = AtomicBool::new(false);

pub fn update_boot_splash(permille: u16, status: &str, _error: bool) {
    boot_prof::splash(permille);
    kprintln!("[boot] {}% {}", permille / 10, status);
}
pub fn release_to_userspace() {}
pub fn wait_ready() { boot_prof::mark(boot_prof::Mark::UsbWaitDone); }

/// No event ever comes, so a caller that waits for one sleeps.
pub fn poll_input_events(_events: &mut [VirtioInputEvent], timeout_ns: i64) -> i64 {
    if timeout_ns == 0 {
        sched_arm64::yield_if_requested();
    } else {
        let never = AtomicU32::new(0);
        sched_arm64::futex_wait(never.as_ptr(), 0, timeout_ns);
    }
    0
}

pub fn pci_device_count() -> u32 { 0 }
pub fn pci_device_info(_: u32) -> Option<PciDeviceDesc> { None }
pub fn pci_config_read32(_: u32, _: u16) -> Option<u32> { None }
pub fn pci_config_write32(_: u32, _: u16, _: u32) -> bool { false }
pub fn pci_map_bar(_: u32, _: u8) -> Option<(u64, u64)> { None }

fn clean(bytes: &[u8]) { mmu::dcache_clean_range(bytes.as_ptr() as u64, bytes.len()); }

/// Copies the console into `zone` from here on. False if it is too small.
pub fn retain(zone: &'static mut [u8]) -> bool {
    let zone = Zone::open(zone, clean);
    let open = zone.is_some();
    *RAMOOPS.lock() = zone;
    open
}

/// Whether a card must promise that a power cut during a write leaves older data alone
/// (`WR_DATA_REL_USR`). That setting is permanent and never changed here. **False is a choice for
/// the trials only**, as nobody has read this card's setting yet. The boot log's first lines tell it:
/// if the bit is set, make this true. Without it, a power cut in the middle of a write, or a
/// watchdog reset that cuts the card's power there, may harm data outside the log. The kernel's own
/// reset waits for the card (`settle_boot_log`). The stock system's writes run the same risk.
const REQUIRE_WR_REL_USR: bool = false;

/// The eMMC's controller, for one user at a time. Threads wait for it asleep. Its user has interrupts masked,
/// but for the sleeps until the card is done. So it is either running and gets on, or asleep in the middle of a
/// transfer. A core that ends the kernel waits for the first, whose reads end at their next step then. From the
/// second it takes the card, as that one may never run again, and if it does it stays away from the card. Once
/// the kernel fails, nobody else gets the card any more.
struct CardLock {
    threads: KMutex<(), { rank::KMUTEX_BLK_DEV }>,
    /// What the user does, in `DOING`, and above that how often the card was taken from one.
    state: AtomicU32,
    /// The user's own: its interrupt mask from before, and whether it may sleep.
    saved: AtomicUsize,
    may_sleep: AtomicBool,
    /// The user ends the kernel.
    is_last: AtomicBool,
}

/// Gives the card back, unless it was taken.
struct CardHold { busy: u32 }
struct IrqsBack(usize);
/// A thread's use of the card. The order is that of the release.
struct CardTurn {
    _hold: CardHold,
    _irqs: IrqsBack,
    _threads: KMutexGuard<'static, (), { rank::KMUTEX_BLK_DEV }>,
}

impl Drop for CardHold {
    fn drop(&mut self) { let _ = CARD.state.compare_exchange(self.busy, self.busy & !CardLock::DOING | CardLock::FREE, Ordering::Release, Ordering::Relaxed); }
}
impl Drop for IrqsBack {
    fn drop(&mut self) { Arm64::restore_irqs(self.0); }
}

impl CardLock {
    const FREE: u32 = 0;
    const BUSY: u32 = 1;
    const ASLEEP: u32 = 2;
    const DOING: u32 = 3;
    const TAKEN: u32 = 4;

    const fn new() -> Self {
        Self { threads: KMutex::new(()), state: AtomicU32::new(Self::FREE), saved: AtomicUsize::new(0), may_sleep: AtomicBool::new(false), is_last: AtomicBool::new(false) }
    }

    /// The card if nobody uses it or, with `takes`, if its user sleeps, and whether that is so. `takes` is for
    /// a kernel that fails, and then nothing else gets the card.
    fn hold(&self, takes: bool) -> Option<(CardHold, bool)> {
        let busy = |word: u32| match word & Self::DOING {
            Self::FREE => Some(word | Self::BUSY),
            Self::ASLEEP if takes => Some((word & !Self::DOING).wrapping_add(Self::TAKEN) | Self::BUSY),
            _ => None,
        };
        let before = self.state.try_update(Ordering::AcqRel, Ordering::Acquire, busy).ok()?;
        let hold = CardHold { busy: busy(before)? };
        // Only with the card in hand is it sure that the last words have not been written yet.
        if !takes && faulted() { return None; }
        self.may_sleep.store(false, Ordering::Relaxed);
        self.is_last.store(takes, Ordering::Relaxed);
        Some((hold, before & Self::DOING == Self::ASLEEP))
    }

    /// Waits for the card. `Stopped` if the kernel fails, or if a core has it that is about to reset the board.
    fn claim(&self, may_sleep: bool) -> Result<CardTurn, Fault> {
        // A thread that the card was taken from never gives up its turn.
        if faulted() { return Err(Fault::Stopped); }
        let threads = CARD.threads.lock();
        let may_sleep = may_sleep && EMMC.can_park();
        let irqs = IrqsBack(Arm64::disable_irqs());
        let (hold, _) = self.hold(false).ok_or(Fault::Stopped)?;
        self.saved.store(irqs.0, Ordering::Relaxed);
        self.may_sleep.store(may_sleep, Ordering::Relaxed);
        Ok(CardTurn { _hold: hold, _irqs: irqs, _threads: threads })
    }

    /// `MmioSpace::wait_irq` for the user.
    fn sleep(&self, timeout_us: u64, arm: &dyn Fn(bool), ready: &dyn Fn() -> bool) -> bool {
        if !self.may_sleep.load(Ordering::Relaxed) || faulted() { return false; }
        let (busy, saved) = (self.state.load(Ordering::Relaxed), self.saved.load(Ordering::Relaxed));
        let asleep = busy & !Self::DOING | Self::ASLEEP;
        // The line is still masked. From the next step on, all that this thread does is to read the status.
        arm(true);
        self.state.store(asleep, Ordering::Release);
        Arm64::restore_irqs(saved);
        EMMC.park(timeout_us.saturating_mul(1000), || {}, ready);
        Arm64::disable_irqs();
        if self.state.compare_exchange(asleep, busy, Ordering::AcqRel, Ordering::Acquire).is_err() {
            // The kernel has ended, and somebody else uses the card for its last words.
            Arm64::restore_irqs(saved);
            loop { EMMC.sleep(u64::MAX); }
        }
        arm(false);
        true
    }
}

/// The registers for the user of `CARD`.
#[derive(Clone, Copy)]
struct CardIo;
impl MmioSpace for CardIo {
    fn read32(&self, addr: u64) -> u32 { PhysMmio(()).read32(addr) }
    fn write32(&self, addr: u64, value: u32) { PhysMmio(()).write32(addr, value) }
    fn delay_us(&self, us: u64) { PhysMmio(()).delay_us(us) }
    fn try_delay_us(&self, us: u64) -> Result<(), SocError> { PhysMmio(()).try_delay_us(us) }
    fn now_us(&self) -> u64 { PhysMmio(()).now_us() }
    fn wait_irq(&self, timeout_us: u64, arm: &dyn Fn(bool), ready: &dyn Fn() -> bool) -> bool { CARD.sleep(timeout_us, arm, ready) }
    fn must_stop(&self) -> bool { faulted() && !CARD.is_last.load(Ordering::Relaxed) }
}

/// Copies the console into the eMMC's log file from here on, if it is there and marked. Early in the boot, as
/// it has the log's lock for all of it.
pub fn open_boot_log(armed: Armed) -> Result<Opened, Fault> {
    let _turn = CARD.claim(false)?;
    let opened = BOOT_LOG.lock().open(CardIo, armed, REQUIRE_WR_REL_USR);
    if let Ok(opened) = &opened { BOOT.store(opened.boot, Ordering::Relaxed); }
    opened
}

/// This boot's number in the log, 0 without a log.
pub fn boot_number() -> u32 { BOOT.load(Ordering::Relaxed) }

/// The sizes of `files` in the stock system's `/lib/firmware`, by reads alone. No other
/// user gets the card meanwhile, for 1.5 s at most.
pub fn stock_files<const N: usize>(armed: Armed, files: [(&str, u64); N]) -> Result<Sizes<N>, Fault> {
    let _turn = CARD.claim(true)?;
    emmc_log::stock_files(CardIo, armed, files)
}

/// Reads a whole file of the stock system to the front of `to`. As for `stock_files`, for 2 s at most. The
/// card is free again when this returns.
pub fn stock_read_file(armed: Armed, path: &str, to: &mut [u8]) -> Result<usize, Fault> {
    let _turn = CARD.claim(true)?;
    emmc_log::stock_read_file(CardIo, armed, path, to)
}

/// The same for a file of slot A, this kernel's own.
pub fn slot_a_read_file(armed: Armed, path: &str, to: &mut [u8]) -> Result<usize, Fault> {
    let _turn = CARD.claim(true)?;
    emmc_log::slot_a_read_file(CardIo, armed, path, to)
}

/// The card for a thread, one turn at a time.
fn card() -> Access<'static, CardIo, impl FnMut() -> RankedIrqGuard<'static, EmmcLog<CardIo>, Arm64, { rank::UART_HW }>, fn() -> u64, impl FnMut() -> Option<CardTurn>> {
    Access { io: CardIo, latch: &FATAL, claim: || CARD.claim(true).ok(), log: || BOOT_LOG.lock(), until_us: last_reset_us }
}

/// Keeps what is known of the counter in step with what was done to it.
fn note_boot_a_left(left: Result<u8, Fault>) -> Result<u8, Fault> {
    BOOT_A_LEFT.store(left.unwrap_or(UNKNOWN), Ordering::Release);
    left
}

/// The loader's `BOOT_A_LEFT` when this kernel last read or wrote it.
pub fn boot_a_left() -> Option<u8> { Some(BOOT_A_LEFT.load(Ordering::Acquire)).filter(|&left| left != UNKNOWN) }

/// Sets the loader's `BOOT_A_LEFT`: with 1 slot A boots once more, with 0 the next reset starts the stock
/// system. `env` is only room to work in.
pub fn confirm_boot_a(armed: Armed, left: u8, env: &mut [u8; ENV_BYTES]) -> Result<(), Fault> {
    note_boot_a_left(card().set_boot_a_left(armed, env, left).map(|()| left)).map(|_| ())
}

/// Checks that `/boot/Image-makepados` and the loader's counter are where a new image needs them. Only reads.
pub fn check_slot_a_image(armed: Armed, env: &mut [u8; ENV_BYTES]) -> Result<ImageFile, Fault> {
    let file = card().find_slot_a_image(armed)?;
    note_boot_a_left(card().boot_a_left(armed, env))?;
    Ok(file)
}

/// Replaces this kernel's image, see [`Access::flash_slot_a_image`].
pub fn flash_slot_a_image<F: FnMut()>(armed: Armed, env: &mut [u8; ENV_BYTES], image: &[u8], sha256: &[u8; 32], feed: F) -> Result<(), Fault> {
    let flashed = card().flash_slot_a_image(armed, env, image, sha256, feed);
    match flashed {
        Ok(()) => BOOT_A_LEFT.store(1, Ordering::Release),
        // How far it got decides what the next boot is.
        Err(_) => { let _ = note_boot_a_left(card().boot_a_left(armed, env)); }
    }
    flashed
}

/// Copies the console's text from byte `offset` of this boot on. Returns how many bytes there were so far,
/// and how many were copied. Of older ones than the last 32 KiB nothing is left: then the copy starts later.
pub fn copy_console_log(offset: u64, out: &mut [u8]) -> (u64, usize) { RECENT.lock().copy(offset, out) }

/// `flush_boot_log` for the boot core before it has a tick. Nothing else feeds the watchdog then, and
/// slow flushes could add up to its period.
pub fn flush_early_boot_log(reason: Reason) {
    super::feed_watchdog();
    flush_boot_log(reason);
}

/// Brings the log file up to date. Its first failure is printed and ends the log. Nothing is
/// written once the kernel fails. It does not feed the watchdog: any core may call this, and only the
/// boot core's tick shows that the boot core still runs.
pub fn flush_boot_log(reason: Reason) {
    // What kept the last lines from the log may be over once this had its turn: they get one more try.
    for _ in 0..2 {
        if BOOT_LOG_CLOSED.load(Ordering::Acquire) { return; }
        let settled = uart8250::settle();
        let written = card().flush(reason, timer::ticks() as u32);
        if let Err(e) = written { kprintln!("[emmc] boot log ended: {:?}", e); }
        if settled { return; }
    }
    // The next flush has them, with this line.
    kprintln!("[emmc] boot log flushed without the console's last lines");
}

/// Ends the log for a reset that is no failure, and waits for the card. A flush under way on another
/// core ends first. A core that died in one keeps the card, so all of this ends at one deadline.
pub fn close_boot_log() {
    BOOT_LOG_CLOSED.store(true, Ordering::Release);
    let until_us = last_reset_us();
    let closed = emmc_log::wait_for_log(&PhysMmio(()), until_us, last_log).map(|mut log| log.close());
    settle_boot_log(closed, until_us);
}

type FatalGuard<T> = UntrackedIrqGuard<'static, T, Arm64, { rank::UART_HW }>;

/// The log and its card, for a core that is about to reset the board or to end the kernel. The card comes first
/// in the release, as the log's guard keeps interrupts masked.
struct LastLog {
    _card: CardHold,
    log: FatalGuard<EmmcLog<CardIo>>,
}
impl Deref for LastLog {
    type Target = EmmcLog<CardIo>;
    fn deref(&self) -> &Self::Target { &self.log }
}
impl DerefMut for LastLog {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.log }
}

/// `None` while another core has either. Only a kernel that fails takes the card from a thread that sleeps.
fn last_log() -> Option<LastLog> {
    let mut log = BOOT_LOG.try_lock_untracked()?;
    let (card, was_asleep) = CARD.hold(faulted())?;
    if was_asleep {
        log.take_over(CardIo);
        irq::mask_line(EMMC.intid());
    }
    Some(LastLog { _card: card, log })
}

/// A lock by `attempt` for the failing core, which waits for another holder up to `wait_ns` and once.
fn fatal_lock<G>(lost: &AtomicBool, wait_ns: u64, attempt: impl Fn() -> Option<G>) -> Option<G> {
    if lost.load(Ordering::Relaxed) { return None; }
    // At least one attempt, even with no time left.
    let guard = attempt()
        .or_else(|| poll_bounded(timer::monotonic_ns, wait_ns, (wait_ns / 10) as u32, || Ok(attempt()), core::hint::spin_loop).ok());
    if guard.is_none() { lost.store(true, Ordering::Relaxed); }
    guard
}
fn fatal_zone() -> Option<FatalGuard<Option<Zone<'static>>>> { fatal_lock(&RAMOOPS_LOST, 5_000_000, || RAMOOPS.try_lock_untracked()) }
/// The text of the boot log, without the card. Nobody has its lock for long while the kernel runs.
fn fatal_boot_text() -> Option<FatalGuard<EmmcLog<CardIo>>> {
    fatal_lock(&BOOT_TEXT_LOST, super::last_reset_ns().saturating_sub(timer::monotonic_ns()).min(5_000_000), || BOOT_LOG.try_lock_untracked())
}
/// Another core may be in the middle of a flush. It stops after the sector it is writing, which
/// takes it 1.1 s at most; a read stops at once. If the card needs longer than that, the reset waits (`settle_boot_log`).
fn fatal_boot_log() -> Option<LastLog> {
    fatal_lock(&BOOT_LOG_LOST, super::last_reset_ns().saturating_sub(timer::monotonic_ns()).min(1_500_000_000), last_log)
}

/// The deadline of everything before a reset, on the clock of `PhysMmio`.
fn last_reset_us() -> u64 { super::last_reset_ns() / 1000 }

/// With the log `closed`, waits until the card has stored the last write, so that a reset does not
/// cut it short, or until the watchdog would soon do it anyway. A failure goes to the UART alone, as
/// every other way of telling it may need the lock that is stuck.
fn settle_boot_log(closed: Result<(), Fault>, until_us: u64) {
    let settled = closed.and_then(|()| emmc_log::before_reset(&PhysMmio(()), &FATAL, until_us, last_log));
    if let Err(e) = settled { uart8250::raw_line(format_args!("[emmc] resetting, perhaps during a write, the card never got ready: {:?}", e)); }
}

/// The boot core's next report is the trial's end.
pub fn trial_ended() { TRIAL_ENDED.store(true, Ordering::Relaxed); }
/// The first core that fails writes its report, to the UART and the retained console.
pub fn begin_fatal(core: u32) -> bool {
    FATAL.set(if core == 0 && TRIAL_ENDED.load(Ordering::Relaxed) { Reason::TrialEnd } else { Reason::Fatal })
}
pub fn append_fatal_bytes(bytes: &[u8]) {
    if let Some(zone) = fatal_zone().as_deref_mut().and_then(Option::as_mut) { zone.append(bytes, clean); }
    if let Some(mut log) = fatal_boot_text() { log.append(bytes); }
}
/// A board on trial goes back to its other boot slot at once; its watchdog is no longer fed, in
/// case this reset fails. Others stay up for a look at the console.
pub fn finish_fatal() {
    if let Some(zone) = fatal_zone().as_deref().and_then(Option::as_ref) { zone.flush(clean); }
    // The guard is gone before the line below, which goes to the log too.
    let written = fatal_boot_log().map(|mut log| log.flush(FATAL.get().unwrap_or(Reason::Fatal), timer::ticks() as u32, &FATAL, last_reset_us()));
    match written {
        Some(Ok(())) => {}
        Some(Err(e)) => uart8250::fatal_line(format_args!("[emmc] the boot log lacks this report: {:?}", e)),
        None => uart8250::fatal_line(format_args!("[emmc] the boot log lacks this report: its lock is held")),
    }
    if super::TRIAL.begun() {
        if FATAL.is_programming() { uart8250::fatal_line(format_args!("[emmc] the card may still be storing a write: the reset waits for it")); }
        settle_boot_log(Ok(()), last_reset_us());
        // The UART's FIFO holds 64 bytes, 0.5 ms.
        timer::delay_us(1_000);
        psci::system_reset();
    }
}
pub fn append(bytes: &[u8], _fatal: bool) {
    if let Some(zone) = RAMOOPS.lock().as_mut() { zone.append(bytes, clean); }
    RECENT.lock().append(bytes);
    if !BOOT_LOG_CLOSED.load(Ordering::Acquire) { BOOT_LOG.lock().append(bytes); }
}
/// `append` for a caller that must not wait: all of `bytes` in every log, or, while another core has
/// one of them, in none.
pub fn try_append(bytes: &[u8]) -> bool {
    // They have the same rank, so lockdep could not track them. None is waited for.
    let Some(mut zone) = RAMOOPS.try_lock_untracked() else { return false };
    let Some(mut recent) = RECENT.try_lock_untracked() else { return false };
    if !BOOT_LOG_CLOSED.load(Ordering::Acquire) {
        let Some(mut log) = BOOT_LOG.try_lock_untracked() else { return false };
        log.append(bytes);
    }
    recent.append(bytes);
    if let Some(zone) = zone.as_mut() { zone.append(bytes, clean); }
    true
}
pub fn faulted() -> bool { FATAL.get().is_some() }

/// A kernel that has not failed and has all its logs, for a test that fails it more than once.
#[cfg(test)]
pub fn start_over() {
    FATAL.clear();
    for end in [&RAMOOPS_LOST, &BOOT_LOG_LOST, &BOOT_TEXT_LOST, &BOOT_LOG_CLOSED] { end.store(false, Ordering::Release); }
}
