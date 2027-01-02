//! Interrupt routes by device generation: the kernel's top half over
//! `makepad_os_core::drv::irq::IrqRegistry`.
//!
//! One [`IrqDomain`] per interrupt controller the kernel dispatches device lines from: the
//! IOAPIC's global system interrupts on x86_64, the GIC's shared peripheral interrupts on the
//! RK3399 and the arm64 virtual board. The controller's dispatcher hands every line to
//! [`IrqDomain::dispatch`] first; a line no attachment registered comes back as `None` and keeps
//! its old handling, so drivers not yet on the contracts are untouched.
//!
//! The top half is one claim, one handler call and one completion: atomics only, no lock, no
//! loop, no console. What the handler reports ([`Progress`]) drives the storm governor: a busy
//! productive line is throttled (masked, and unmasked by an executive timer at the end of its
//! spacing), a line that keeps firing with nothing to do is masked as a fault until its owner is
//! reset. Each such decision writes a flight record.

use super::record;
#[cfg(not(test))]
use crate::executive::timer::{self, Event};
#[cfg(test)]
use super::timer::{self, Event};
use core::sync::atomic::{AtomicUsize, Ordering};
use makepad_os_core::drv::irq::{Completion, DropReason, IrqAction, IrqClaim, IrqRegistry, Progress, RouteId, StormState};
use makepad_os_core::drv::resources::Generation;
#[cfg(any(test, target_arch = "x86_64", all(feature = "board-rk3399", not(feature = "board-apple"))))]
use makepad_os_core::{
    drv::irq::{IrqDiagnostics, IrqError, IrqHandle, StormPolicy},
    drv::lifecycle::IrqRetired,
    drv::resources::{DeviceId, Trigger},
    safe_hw::poll_bounded,
};

/// A device's bottom half for one interrupt of its `generation`: look at the producer, retire
/// what completed, and say whether there was anything to do.
pub type Handler = fn(Generation) -> Progress;

/// What a storm window allows a device line before the governor steps in: a VirtIO device on a
/// virtual machine completes at most a few thousand requests a second, and never fires empty
/// more than a few times in a row.
#[cfg(any(test, target_arch = "x86_64", all(feature = "board-rk3399", not(feature = "board-apple"))))]
pub const DEVICE_STORM: StormPolicy = StormPolicy { window_ns: 100_000_000, max_arrivals: 20_000, max_empty: 2_000, mask_after: 3 };

/// How long retiring a device waits for one of its handlers still running on another core.
#[cfg(any(test, target_arch = "x86_64", all(feature = "board-rk3399", not(feature = "board-apple"))))]
const RETIRE_TIMEOUT_NS: u64 = 10_000_000;

/// Whether a line still delivers, as the thread that sleeps on it sees it: a device found done at
/// the end of a full timeout never woke anybody. A few in a row and its owner polls instead.
#[cfg(any(test, all(target_arch = "aarch64", feature = "board-rk3399", not(feature = "board-apple"))))]
#[derive(Default)]
pub struct MissedIrqs(core::sync::atomic::AtomicU32);

#[cfg(any(test, all(target_arch = "aarch64", feature = "board-rk3399", not(feature = "board-apple"))))]
impl MissedIrqs {
    /// One may be an interrupt that raced the timeout; this many in a row are not.
    pub const LIMIT: u32 = 3;

    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicU32::new(0))
    }

    /// The line woke its waiter.
    pub fn delivered(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    /// A wait timed out. True once the line is not to be trusted any more; a device that is
    /// still busy says nothing about its line.
    pub fn timed_out(&self, device_done: bool) -> bool {
        device_done && self.0.fetch_add(1, Ordering::Relaxed) + 1 >= Self::LIMIT
    }
}

/// Masks and unmasks one controller's lines. Statically dispatched.
pub trait LineControl {
    fn mask(route: RouteId);
    fn unmask(route: RouteId);
}

/// The routes of one controller, `N` lines indexed by their native number.
pub struct IrqDomain<C: LineControl, const N: usize> {
    registry: IrqRegistry<N>,
    handlers: [AtomicUsize; N],
    controller: core::marker::PhantomData<C>,
}

impl<C: LineControl, const N: usize> IrqDomain<C, N> {
    pub const fn new() -> Self {
        Self { registry: IrqRegistry::new(), handlers: [const { AtomicUsize::new(0) }; N], controller: core::marker::PhantomData }
    }

    /// Registers `route` for `owner`'s `generation` and unmasks the line.
    #[cfg(any(test, target_arch = "x86_64", all(feature = "board-rk3399", not(feature = "board-apple"))))]
    pub fn attach(&self, route: RouteId, owner: DeviceId, generation: Generation, trigger: Trigger, handler: Handler) -> Result<IrqHandle, IrqError> {
        // The handler goes in once the route is won and before it is live: a refused attach
        // leaves the owner's handler alone, and a claim that sees the registration finds its own.
        let handle = self.registry.register_with(route, owner, generation, trigger, DEVICE_STORM, || {
            self.handlers[usize::from(route.0)].store(handler as usize, Ordering::Release);
        })?;
        C::unmask(route);
        Ok(handle)
    }

    /// The top half of `route`. `raw` is the controller's acknowledgement, returned unchanged as
    /// the end-of-interrupt value of an attachment's route, live or retired; `None`: no
    /// attachment ever registered this line, and the dispatcher's own handling applies.
    #[cfg_attr(relax, makepad::irq_context)]
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "registered handlers are fn pointers; each one carries its own irq_context contract"))]
    pub fn dispatch(&self, route: RouteId, raw: u32, now_ns: u64) -> Option<u32> {
        match self.registry.claim(route, raw, now_ns) {
            IrqClaim::Deliver { token, generation, .. } => {
                let progress = match self.handlers[usize::from(route.0)].load(Ordering::Acquire) {
                    0 => Progress::Empty,
                    handler => {
                        // SAFETY: only `attach` stores here, and only a `Handler`; zero is no handler.
                        let handler = unsafe { core::mem::transmute::<usize, Handler>(handler) };
                        handler(generation)
                    }
                };
                let Completion { eoi, action } = self.registry.complete(token, progress, now_ns);
                self.act(route, generation, action);
                Some(eoi.raw())
            }
            IrqClaim::Dropped { token, reason: DropReason::Spurious } => {
                let _ = self.registry.finish_dropped(token);
                None
            }
            IrqClaim::Dropped { token, reason } => {
                // A retired or fault-masked line stays masked until its owner comes back.
                C::mask(route);
                let eoi = self.registry.finish_dropped(token);
                if reason == DropReason::Masked {
                    self.note(route);
                }
                Some(eoi.raw())
            }
        }
    }

    fn act(&self, route: RouteId, generation: Generation, action: IrqAction) {
        match action {
            IrqAction::Unmask => {}
            IrqAction::Throttle { until_ns } => {
                C::mask(route);
                if timer::arm(until_ns, Event::unthrottle(route, generation)).is_err() {
                    // No executive timer slot: unmask now and let the next window decide again.
                    C::unmask(route);
                }
                self.note(route);
            }
            IrqAction::KeepMasked => {
                C::mask(route);
                self.note(route);
            }
        }
    }

    fn note(&self, route: RouteId) {
        if let Some(diagnostics) = self.registry.diagnostics(route) {
            record(diagnostics.flight());
        }
    }

    /// The executive timer of a line throttled under `generation` (as [`Event::unthrottle`]
    /// keeps it) fired: unmask it unless it was retired, masked as a fault or registered again
    /// meanwhile.
    pub fn unthrottle(&self, route: RouteId, generation: u64) {
        if self.registry.diagnostics(route).is_some_and(|d| !d.retired && d.state != StormState::MaskedFault && timer::event_generation(d.generation) == generation) {
            C::unmask(route);
        }
    }

    /// Masks and retires every route of `device` from generation `through` or older, waiting a
    /// bounded time for handlers still running elsewhere: the evidence a reset or detach needs.
    #[cfg(any(test, target_arch = "x86_64", all(feature = "board-rk3399", not(feature = "board-apple"))))]
    pub fn retire(&self, device: DeviceId, through: Generation) -> Result<IrqRetired, IrqError> {
        for index in 0..N {
            let route = RouteId(index as u16);
            if self.registry.diagnostics(route).is_some_and(|d| d.owner == device && !d.retired && d.generation.0 <= through.0) {
                C::mask(route);
            }
        }
        // A route proved quiet keeps no handler: a later owner's claim can only find its own.
        let retire = || self.registry.retire_device_with(device, through, |route| self.handlers[usize::from(route.0)].store(0, Ordering::Release));
        let mut last = retire();
        // A handler still running elsewhere finishes in microseconds; the deadline bounds a wedge.
        let _ = poll_bounded(super::now_ns, RETIRE_TIMEOUT_NS, u32::MAX, || {
            if !matches!(last, Err(IrqError::HandlersInFlight { .. })) {
                return Ok(Some(()));
            }
            last = retire();
            Ok(None)
        }, core::hint::spin_loop);
        last
    }

    /// The state of `device`'s first route, for a fault capture.
    #[cfg(any(test, target_arch = "x86_64", all(feature = "board-rk3399", not(feature = "board-apple"))))]
    pub fn diagnostics_of(&self, device: DeviceId) -> Option<IrqDiagnostics> {
        (0..N).find_map(|index| self.registry.diagnostics(RouteId(index as u16)).filter(|d| d.owner == device))
    }
}

/// The IOAPIC's global system interrupts: route `n` is GSI `n`, vector `VEC_IRQ_BASE + n`.
#[cfg(all(target_arch = "x86_64", not(test)))]
pub struct IoApicLines;

#[cfg(all(target_arch = "x86_64", not(test)))]
impl LineControl for IoApicLines {
    fn mask(route: RouteId) {
        use makepad_os_core::hal::IrqController;
        crate::arch::x86_64::apic::PlatformIrqController.disable(u32::from(route.0));
    }
    fn unmask(route: RouteId) {
        use makepad_os_core::hal::IrqController;
        crate::arch::x86_64::apic::PlatformIrqController.enable(u32::from(route.0));
    }
}

#[cfg(all(target_arch = "x86_64", not(test)))]
pub static DEVICES: IrqDomain<IoApicLines, { crate::arch::x86_64::idt::IRQ_LINES }> = IrqDomain::new();

/// The GIC's interrupt ids: route `n` is INTID `n`. Device lines are SPIs (32 and up).
#[cfg(all(target_arch = "aarch64", feature = "board-rk3399", not(feature = "board-apple"), not(test)))]
pub struct GicLines;

#[cfg(all(target_arch = "aarch64", feature = "board-rk3399", not(feature = "board-apple"), not(test)))]
impl LineControl for GicLines {
    fn mask(route: RouteId) {
        crate::arch::arm64::irq::mask_line(u32::from(route.0));
    }
    fn unmask(route: RouteId) {
        crate::arch::arm64::irq::unmask_line(u32::from(route.0));
    }
}

/// The virtual board's GICv3 has 64 SPIs on top of the 32 private interrupts, the RK3399's
/// under 224. A line past the table is masked like any line without a route.
#[cfg(all(target_arch = "aarch64", feature = "board-rk3399", not(feature = "board-apple"), not(test)))]
pub static DEVICES: IrqDomain<GicLines, { if cfg!(feature = "board-virt") { 96 } else { 256 } }> = IrqDomain::new();

/// The executive timer of a throttled line fired.
#[cfg(not(test))]
pub fn on_unthrottle(route: RouteId, generation: u64) {
    DEVICES.unthrottle(route, generation);
}
