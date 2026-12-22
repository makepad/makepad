//! AIC3 wakeups for device engines that complete asynchronously: the resident
//! encoder (`SCALER0`, `AVE`), the GPU firmware mailbox (`gfx-asc`), the
//! display coprocessor mailbox (`DCP`) and the SSD's completion queue (`ANS`).
//! Each engine owns disjoint lines and one futex word. Acknowledging a line masks it until its engine arms it again, so
//! a level-sensitive source cannot storm while its owner drains the device.
//! Only the device status or reply can finish a job.
use super::{AppleAic, AicLayout, Regs};
use alloc::boxed::Box;
use core::{arch::asm, cell::Cell, ptr, sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering}};

struct Controller { base: Regs, event: Regs, layout: AicLayout }
struct Line { id: u32, hits: AtomicU32 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine { Scaler, Ave, Gfx, Dcp, Ans }

const ALL: [Engine; 5] = [Engine::Scaler, Engine::Ave, Engine::Gfx, Engine::Dcp, Engine::Ans];
const ENGINES: usize = ALL.len();

impl Engine {
    const fn index(self) -> usize { self as usize }
}

static AIC: AtomicPtr<Controller> = AtomicPtr::new(ptr::null_mut());
static LINES: [AtomicPtr<Box<[Line]>>; ENGINES] = [const { AtomicPtr::new(ptr::null_mut()) }; ENGINES];
/// The futex word an engine's interrupt advances. Null: the engine's own `SEQ`.
static WORDS: [AtomicPtr<AtomicU32>; ENGINES] = [const { AtomicPtr::new(ptr::null_mut()) }; ENGINES];
static SEQ: [AtomicU32; ENGINES] = [const { AtomicU32::new(0) }; ENGINES];
/// One bit per engine with a wake the scheduler has not delivered yet.
static PENDING: AtomicU32 = AtomicU32::new(0);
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
        if valid {
            if let Some(word) = word {
                WORDS[engine.index()].store(ptr::from_ref(word).cast_mut(), Ordering::Release);
            }
            let table: Box<[Line]> = ids.iter().map(|&id| Line { id, hits: AtomicU32::new(0) }).collect();
            LINES[engine.index()].store(Box::into_raw(Box::new(table)), Ordering::Release);
        }
        valid
    };
    REGISTERING.store(false, Ordering::Release);
    ok
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "inline asm: barrier and event"))]
pub fn ack() -> bool {
    let Some(ctl) = controller() else { return false };
    if !ready() { return false; }
    let Ok(event) = ctl.event.read(0) else { return false };
    let Some(id) = ctl.layout.decode_event(event) else { return true };
    for engine in ALL {
        let Some(line) = lines(engine.index()).iter().find(|line| line.id == id) else { continue };
        line.hits.fetch_add(1, Ordering::Relaxed);
        word(engine).fetch_add(1, Ordering::Release);
        PENDING.fetch_or(1 << engine.index(), Ordering::Release);
        super::super::sched_arm64::request_resched();
        // SAFETY: wake idle cores to drain the pending event outside IRQ context.
        unsafe { asm!("dsb sy", "sev", options(nostack)) }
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

fn set_masked(engine: Engine, masked: bool) -> bool {
    let Some(ctl) = controller() else { return false };
    let lines = lines(engine.index());
    !lines.is_empty() && mask(ctl, lines, masked)
}

/// Unmasks `engine`'s lines for one interrupt. Its owner arms after draining
/// the device, so a still-asserted level source fires again at once.
pub fn arm(engine: Engine) -> bool { set_masked(engine, false) }

/// Masks `engine`'s lines until the next [`arm`], before its device goes down.
pub fn disarm(engine: Engine) -> bool { set_masked(engine, true) }

/// Interrupts taken on `engine`'s own lines; its futex word may also move for other wakers.
pub fn hits(engine: Engine) -> u32 {
    lines(engine.index()).iter().fold(0, |n, line| n.wrapping_add(line.hits.load(Ordering::Relaxed)))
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

pub struct Wait {
    ctl: &'static Controller,
    engine: Engine,
    lines: &'static [Line],
    seen: Cell<u32>,
    first: Cell<bool>,
}

impl Wait {
    pub fn arm(engine: Engine) -> Option<Self> {
        let ctl = controller()?;
        let lines = lines(engine.index());
        if lines.is_empty() { return None; }
        let wait = Self { ctl, engine, lines, seen: Cell::new(sequence(engine)), first: Cell::new(true) };
        mask(ctl, lines, false).then_some(wait)
    }

    pub fn sleep(&self) {
        // Snapshot precedes the caller's device check. The scheduler compares
        // again under its lock. A timeout also covers early or absent doorbells.
        // Give the first interrupt up to one scheduler slice. A one-shot
        // source may already have fired when a reply is still outstanding.
        let timeout = if self.first.replace(false) { 4_000_000 } else { 300_000 };
        self.seen.set(wait(self.engine, self.seen.get(), timeout));
    }
}

impl Drop for Wait {
    fn drop(&mut self) { mask(self.ctl, self.lines, true); }
}

pub fn counts(mut visit: impl FnMut(u32, u32)) {
    for engine in 0..ENGINES {
        for line in lines(engine) {
            visit(line.id, line.hits.load(Ordering::Relaxed));
        }
    }
}
