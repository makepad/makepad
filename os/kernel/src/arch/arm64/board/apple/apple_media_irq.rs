//! AIC3 wakeups for device engines that complete asynchronously: the resident
//! encoder (`SCALER0`, `AVE`), the GPU firmware mailbox (`gfx-asc`), the
//! display coprocessor mailbox (`DCP`), the SSD's completion queue (`ANS`) and the
//! input controllers (USB hosts, the PCIe Bluetooth function), the Ethernet function, the USB
//! console's device port and the video decoder (`AVD`).
//! Each engine owns disjoint lines and one futex word. Acknowledging a line masks it until its engine arms it again, so
//! a level-sensitive source cannot storm while its owner drains the device.
//! Only the device status or reply can finish a job.
//!
//! Every line is a route of [`ROUTES`], the driver contract's interrupt registry: an
//! acknowledgement stays claimed until its engine arms the line again and reports whether the
//! wake found work. A line that keeps firing for nothing is masked there as a fault, and
//! [`arm`] then fails, so its owner polls.
use super::{AppleAic, AicLayout, Regs};
use super::super::apple_boot::apple_jit::house_policy::MissedIrqs;
use alloc::{boxed::Box, vec::Vec};
use core::{arch::asm, cell::Cell, ptr, sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, Ordering}};
use makepad_os_core::drv::irq::{IrqAckToken, IrqAction, IrqClaim, IrqRegistry, Progress, RouteId, StormPolicy};
use makepad_os_core::drv::resources::{DeviceId, Generation, Trigger};
use makepad_os_core::sync::IrqSpinLock;
use super::super::{timer, Arm64};

struct Controller { base: Regs, event: Regs, layout: AicLayout }
struct Line {
    id: u32,
    route: RouteId,
    hits: AtomicU32,
    /// The acknowledgement its engine has not answered yet. Held for one move at a time.
    claimed: IrqSpinLock<Option<IrqAckToken>, Arm64>,
    /// A wake through this line has found work.
    proven: AtomicBool,
    /// Wakes for nothing before the first useful one.
    empties: AtomicU32,
}

const ROUTE_COUNT: usize = 64;
static ROUTES: IrqRegistry<ROUTE_COUNT> = IrqRegistry::new();
static NEXT_ROUTE: AtomicU16 = AtomicU16::new(0);
/// A busy engine is never held back. One whose wakes find nothing for three seconds is masked.
const STORM: StormPolicy = StormPolicy { window_ns: 1_000_000_000, max_arrivals: u32::MAX, max_empty: 1_000, mask_after: 3 };
/// Of a device's candidate lines, those that fire this often for nothing stay masked.
const UNPROVEN_EMPTIES: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine { Scaler, Ave, Gfx, Dcp, Ans, Usb0, Usb1, Usb2, Usb3, PcieUsb0, PcieUsb1, Bluetooth, Ethernet, UsbConsole, Avd }

const ALL: [Engine; 15] = [
    Engine::Scaler, Engine::Ave, Engine::Gfx, Engine::Dcp, Engine::Ans, Engine::Usb0, Engine::Usb1, Engine::Usb2, Engine::Usb3,
    Engine::PcieUsb0, Engine::PcieUsb1, Engine::Bluetooth, Engine::Ethernet, Engine::UsbConsole, Engine::Avd,
];
const ENGINES: usize = ALL.len();

impl Engine {
    const fn index(self) -> usize { self as usize }

    /// The engine of USB-C host port `n`, `None` beyond the ones that exist.
    pub fn usb_host(n: usize) -> Option<Self> { [Self::Usb0, Self::Usb1, Self::Usb2, Self::Usb3].get(n).copied() }

    /// The engine of the `n`th PCIe xHCI controller.
    pub fn pcie_usb(n: usize) -> Option<Self> { [Self::PcieUsb0, Self::PcieUsb1].get(n).copied() }
}

static AIC: AtomicPtr<Controller> = AtomicPtr::new(ptr::null_mut());
static LINES: [AtomicPtr<Box<[Line]>>; ENGINES] = [const { AtomicPtr::new(ptr::null_mut()) }; ENGINES];
/// The futex word an engine's interrupt advances. Null: the engine's own `SEQ`.
static WORDS: [AtomicPtr<AtomicU32>; ENGINES] = [const { AtomicPtr::new(ptr::null_mut()) }; ENGINES];
static SEQ: [AtomicU32; ENGINES] = [const { AtomicU32::new(0) }; ENGINES];
/// One bit per engine with a wake the scheduler has not delivered yet.
static PENDING: AtomicU32 = AtomicU32::new(0);
/// Interrupts that found their engine without an undelivered wake. The others of a burst join it.
static WAKES: AtomicU32 = AtomicU32::new(0);
/// Registration happens a few times per boot, never from interrupt context.
static REGISTERING: AtomicBool = AtomicBool::new(false);

pub(super) fn publish(aic: &AppleAic<'_>) {
    // The boot CPU owns registration. Do not retain its borrowed CPU list.
    let ctl = Controller { base: aic.base, event: aic.event, layout: aic.layout };
    AIC.store(Box::into_raw(Box::new(ctl)), Ordering::Release);
}

fn controller() -> Option<&'static Controller> {
    // SAFETY: the boot CPU publishes an immutable allocation for the kernel lifetime.
    unsafe { AIC.load(Ordering::Acquire).as_ref() }
}

fn lines(engine: usize) -> &'static [Line] {
    // SAFETY: published once per engine, never reclaimed or mutated except atomically.
    unsafe { LINES[engine].load(Ordering::Acquire).as_ref() }.map_or(&[], |lines| &lines[..])
}

fn word(engine: Engine) -> &'static AtomicU32 {
    // SAFETY: registration only stores `'static` words.
    unsafe { WORDS[engine.index()].load(Ordering::Acquire).as_ref() }.unwrap_or(&SEQ[engine.index()])
}

/// True once any engine owns a line: external IRQs may then be unmasked.
pub fn ready() -> bool { LINES.iter().any(|lines| !lines.load(Ordering::Acquire).is_null()) }

/// The encoder's two engines register together. One-shot masks require
/// disjoint, complete lists of owned device lines.
pub fn register(scaler: &[u32], ave: &[u32]) -> bool {
    let Some(ctl) = controller() else { return false };
    super::super::apple_boot::apple_m0_contract::valid_media_irqs(ctl.layout, scaler, ave)
        && register_engine(Engine::Scaler, scaler, None)
        && register_engine(Engine::Ave, ave, None)
}

/// Gives `engine` its device lines, masked until [`arm`]. `word`, when given, is
/// the futex word its owner already sleeps on. Registering the same lines again
/// (a reopened device) succeeds and keeps the first word.
pub fn register_engine(engine: Engine, ids: &[u32], word: Option<&'static AtomicU32>) -> bool {
    let Some(ctl) = controller() else { return false };
    while REGISTERING.swap(true, Ordering::Acquire) { core::hint::spin_loop(); }
    let owned = lines(engine.index());
    let ok = if !owned.is_empty() {
        owned.len() == ids.len() && owned.iter().zip(ids).all(|(line, &id)| line.id == id)
    } else {
        let valid = !ids.is_empty() && ids.iter().enumerate().all(|(i, &id)| {
            id != 0 && ctl.layout.mask_word(id, true).is_some() && !ids[..i].contains(&id)
                && (0..ENGINES).all(|other| lines(other).iter().all(|line| line.id != id))
        });
        let table = if valid { route_lines(engine, ids) } else { None };
        if let Some(table) = table {
            if let Some(word) = word {
                WORDS[engine.index()].store(ptr::from_ref(word).cast_mut(), Ordering::Release);
            }
            LINES[engine.index()].store(Box::into_raw(Box::new(table)), Ordering::Release);
            true
        } else {
            false
        }
    };
    REGISTERING.store(false, Ordering::Release);
    ok
}

/// One registry route per line. Called under `REGISTERING`; `None` once the routes ran out.
fn route_lines(engine: Engine, ids: &[u32]) -> Option<Box<[Line]>> {
    let first = NEXT_ROUTE.load(Ordering::Relaxed);
    let end = usize::from(first) + ids.len();
    if end > ROUTE_COUNT { return None; }
    let mut table = Vec::with_capacity(ids.len());
    for (route, &id) in (first..).map(RouteId).zip(ids) {
        ROUTES.register(route, DeviceId(engine.index() as u32), Generation(1), Trigger::AutoMaskedEvent, STORM).ok()?;
        table.push(Line {
            id, route, hits: AtomicU32::new(0), claimed: IrqSpinLock::new(None), proven: AtomicBool::new(false), empties: AtomicU32::new(0),
        });
        NEXT_ROUTE.store(route.0 + 1, Ordering::Relaxed);
    }
    Some(table.into_boxed_slice())
}

impl Line {
    /// Answers the outstanding acknowledgement, if any. False when the line must stay masked.
    fn settle(&self, useful: bool, now: u64) -> bool {
        let token = self.claimed.lock().take();
        let Some(token) = token else { return self.usable() };
        if useful {
            self.proven.store(true, Ordering::Relaxed);
        } else if !self.proven.load(Ordering::Relaxed) {
            self.empties.fetch_add(1, Ordering::Relaxed);
        }
        // The AIC masked the line as it was read: there is no end-of-interrupt to write.
        let done = ROUTES.complete(token, if useful { Progress::Useful(1) } else { Progress::Empty }, now);
        done.action != IrqAction::KeepMasked && self.usable()
    }

    fn usable(&self) -> bool { self.proven.load(Ordering::Relaxed) || self.empties.load(Ordering::Relaxed) < UNPROVEN_EMPTIES }
}

pub fn ack() -> bool {
    let Some(ctl) = controller() else { return false };
    if !ready() { return false; }
    let Ok(event) = ctl.event.read(0) else { return false };
    let Some(id) = ctl.layout.decode_event(event) else { return true };
    for engine in ALL {
        let Some(line) = lines(engine.index()).iter().find(|line| line.id == id) else { continue };
        match ROUTES.claim(line.route, event, timer::monotonic_ns()) {
            IrqClaim::Deliver { token, .. } => {
                let old = line.claimed.lock().replace(token);
                if let Some(old) = old { let _ = ROUTES.complete(old, Progress::Useful(0), timer::monotonic_ns()); }
            }
            IrqClaim::Dropped { token, .. } => {
                let _ = ROUTES.finish_dropped(token);
                break;
            }
        }
        line.hits.fetch_add(1, Ordering::Relaxed);
        word(engine).fetch_add(1, Ordering::Release);
        let bit = 1 << engine.index();
        if PENDING.fetch_or(bit, Ordering::Release) & bit == 0 { WAKES.fetch_add(1, Ordering::Relaxed); }
        // Completes the wait here and interrupts the one core its thread goes to.
        super::super::sched_arm64::deliver_device_wakes();
        super::super::apple_boot::apple_jit::note_clock_demand();
        break;
    }
    true
}

/// The futex key of the lowest-numbered engine with an undelivered wake, whose
/// bit it clears. Callers repeat until `None`; only a fresh interrupt sets a bit again.
pub fn take_wake() -> Option<usize> {
    let pending = PENDING.load(Ordering::Acquire);
    if pending == 0 { return None; }
    let bit = pending & pending.wrapping_neg();
    PENDING.fetch_and(!bit, Ordering::AcqRel);
    let engine = ALL[bit.trailing_zeros() as usize];
    Some(word(engine).as_ptr() as usize)
}

/// `useful`: what the wakes since the last unmask found. True once a line is unmasked.
fn unmask(ctl: &Controller, lines: &[Line], useful: bool) -> bool {
    let now = timer::monotonic_ns();
    let mut open = false;
    for line in lines {
        if line.settle(useful, now) { open |= mask(ctl, core::slice::from_ref(line), false); }
    }
    open
}

fn mask(ctl: &Controller, lines: &[Line], masked: bool) -> bool {
    let mut ok = true;
    for line in lines {
        let Some((addr, bit)) = ctl.layout.mask_word(line.id, masked) else { return false };
        ok &= ctl.base.write(addr as u32, bit).is_ok();
    }
    // SAFETY: complete AIC writes before the next device status check or lease transfer.
    unsafe { asm!("dsb sy", options(nostack)) }
    ok
}


/// Unmasks `engine`'s lines for one interrupt. Its owner arms after draining
/// the device, so a still-asserted level source fires again at once.
pub fn arm(engine: Engine) -> bool { arm_after(engine, true) }

/// [`arm`] for an owner that knows whether the last wake found work. False once every line of
/// the engine is masked as a fault.
pub fn arm_after(engine: Engine, useful: bool) -> bool {
    let Some(ctl) = controller() else { return false };
    unmask(ctl, lines(engine.index()), useful)
}

/// Masks `engine`'s lines until the next [`arm`], before its device goes down.
pub fn disarm(engine: Engine) -> bool {
    let Some(ctl) = controller() else { return false };
    let lines = lines(engine.index());
    !lines.is_empty() && mask(ctl, lines, true)
}

/// Interrupts taken on `engine`'s own lines; its futex word may also move for other wakers.
pub fn hits(engine: Engine) -> u32 {
    lines(engine.index()).iter().fold(0, |n, line| n.wrapping_add(line.hits.load(Ordering::Relaxed)))
}

/// Interrupts taken on every engine's lines since boot, and the wakes they made. Both wrap.
pub fn totals() -> (u32, u32) {
    (ALL.into_iter().fold(0, |n, engine| n.wrapping_add(hits(engine))), WAKES.load(Ordering::Relaxed))
}

/// Whether the boot arguments leave device interrupts on: `mkp_irq=0` has every device that can
/// be polled polled.
pub fn allowed(bootargs: Option<&str>) -> bool {
    !bootargs.is_some_and(|args| args.split_ascii_whitespace().any(|arg| arg == "mkp_irq=0"))
}

/// [`allowed`] by this boot's own arguments.
pub fn boot_allows() -> bool {
    use super::super::apple_mmu;
    let fdt = apple_mmu::fdt_region();
    // SAFETY: the boot FDT stays mapped read-only at `fdt_va` for the kernel's lifetime.
    let bytes = unsafe { core::slice::from_raw_parts(apple_mmu::fdt_va() as *const u8, fdt.size as usize) };
    makepad_os_core::dtb::DtbView::parse(bytes).is_ok_and(|dtb| allowed(dtb.chosen_bootargs()))
}

/// Wakes whoever sleeps on `engine`'s word, from a thread and without an interrupt.
pub fn notify(engine: Engine) {
    let word = word(engine);
    word.fetch_add(1, Ordering::Release);
    super::super::sched_arm64::futex_wake(word.as_ptr(), i32::MAX as _);
}

/// The current value of `engine`'s futex word, for a waiter's snapshot.
pub fn sequence(engine: Engine) -> u32 { word(engine).load(Ordering::Acquire) }

/// Sleeps until `engine`'s word moves past `seen` or `timeout_ns` passes (`< 0`:
/// without limit, `0`: no sleep). Returns the word's value after the wait.
pub fn wait(engine: Engine, seen: u32, timeout_ns: i64) -> u32 {
    let word = word(engine);
    if timeout_ns != 0 {
        super::super::sched_arm64::futex_wait(word.as_ptr(), seen, timeout_ns);
    }
    word.load(Ordering::Acquire)
}

static MISSED: [MissedIrqs; ENGINES] = [const { MissedIrqs::new() }; ENGINES];

/// One job's wait for its engine: the caller looks at the device, then sleeps, until it is done.
pub struct Wait {
    engine: Engine,
    seen: Cell<u32>,
    hits: Cell<u32>,
    /// Interrupts of this job that did not end it.
    refires: Cell<u32>,
    timed_out: Cell<bool>,
}

impl Wait {
    /// A trusted line only needs a look for the interrupt it might lose.
    const GUARD_NS: i64 = 4_000_000;
    const POLL_NS: i64 = 300_000;
    /// A job that interrupts more often holds its line up: it is polled to its end.
    const MAX_REFIRES: u32 = 16;

    pub fn arm(engine: Engine) -> Option<Self> {
        if lines(engine.index()).is_empty() { return None; }
        let wait = Self {
            engine, seen: Cell::new(sequence(engine)), hits: Cell::new(hits(engine)), refires: Cell::new(0), timed_out: Cell::new(false),
        };
        arm(engine).then_some(wait)
    }

    pub fn sleep(&self) { self.sleep_for(Self::GUARD_NS, || Self::POLL_NS); }

    /// Sleeps until the interrupt, at most `guard_ns`, or `poll_ns` where the line is not
    /// trusted. The snapshot precedes the caller's look at the device, and the scheduler compares
    /// again under its lock. An interrupt that did not end the job masked its line: this arms it
    /// again and returns at once, for a look at what came in between.
    pub fn sleep_for(&self, guard_ns: i64, poll_ns: impl FnOnce() -> i64) {
        self.seen.set(sequence(self.engine));
        if self.take_hit() {
            self.refires.set(self.refires.get() + 1);
            if self.refires.get() <= Self::MAX_REFIRES && arm_after(self.engine, false) { return; }
        }
        let before = self.seen.get();
        let after = wait(self.engine, before, if self.trusted() { guard_ns } else { poll_ns() });
        self.timed_out.set(after == before);
        self.seen.set(after);
    }

    pub fn trusted(&self) -> bool { self.refires.get() <= Self::MAX_REFIRES && MISSED[self.engine.index()].trusted() }

    fn take_hit(&self) -> bool {
        let hits = hits(self.engine);
        let hit = self.hits.replace(hits) != hits;
        if hit {
            MISSED[self.engine.index()].delivered();
            self.timed_out.set(false);
        }
        hit
    }
}

impl Drop for Wait {
    /// The job is over. If a timeout told, its line did not.
    fn drop(&mut self) {
        if !self.take_hit() && self.timed_out.get() { MISSED[self.engine.index()].missed(); }
        disarm(self.engine);
    }
}

pub fn counts(mut visit: impl FnMut(u32, u32)) {
    for engine in 0..ENGINES {
        for line in lines(engine) {
            visit(line.id, line.hits.load(Ordering::Relaxed));
        }
    }
}
