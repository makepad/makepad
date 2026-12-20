//! Operation deadlines that nest, on top of `safe_hw::poll_bounded`.
//!
//! A [`Deadline`] is an absolute monotonic time plus an independent iteration budget, so a
//! frozen or slow counter still ends the wait. A child operation never outlives its parent:
//! it gets at most the parent's remaining time and iterations. [`poll_until`] checks the
//! deadline on every iteration, the ones that handled unrelated traffic as much as the empty
//! ones, and every timeout names the device, its generation, the operation, the register, the
//! status it waited for and the last status it saw.
#![forbid(unsafe_code)]

use crate::safe_hw::{poll_bounded, PollError};
use core::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId(pub u32);

/// A device's native generation: bumped by every reset or re-probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Generation(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegisterId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationKind {
    Probe,
    Reset,
    Configure,
    Command,
    Mailbox,
    Flush,
    Quiesce,
    Other(u32),
}

/// An absolute deadline on a wrapping monotonic clock, and a budget of iterations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deadline {
    start_ns: u64,
    timeout_ns: u64,
    budget: u32,
    used: u32,
}

impl Deadline {
    pub const fn new(now_ns: u64, timeout_ns: u64, max_iterations: u32) -> Self {
        Self { start_ns: now_ns, timeout_ns, budget: max_iterations, used: 0 }
    }

    pub fn elapsed_ns(&self, now_ns: u64) -> u64 {
        now_ns.wrapping_sub(self.start_ns)
    }

    pub fn remaining_ns(&self, now_ns: u64) -> u64 {
        self.timeout_ns.saturating_sub(self.elapsed_ns(now_ns))
    }

    pub fn expired(&self, now_ns: u64) -> bool {
        self.elapsed_ns(now_ns) >= self.timeout_ns
    }

    pub fn iterations_left(&self) -> u32 {
        self.budget - self.used
    }

    /// A nested deadline: no later than this one and no more iterations than it has left.
    pub fn child(&self, now_ns: u64, timeout_ns: u64, max_iterations: u32) -> Self {
        Self::new(now_ns, timeout_ns.min(self.remaining_ns(now_ns)), max_iterations.min(self.iterations_left()))
    }

    fn charge(&mut self, iterations: u32) {
        self.used = self.used.saturating_add(iterations).min(self.budget);
    }
}

/// One accountable hardware operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Operation {
    pub device: DeviceId,
    pub generation: Generation,
    pub kind: OperationKind,
    pub deadline: Deadline,
}

impl Operation {
    /// A step of this operation on the same device generation, inside its deadline.
    pub fn child(&self, kind: OperationKind, now_ns: u64, timeout_ns: u64, max_iterations: u32) -> Self {
        Self { kind, deadline: self.deadline.child(now_ns, timeout_ns, max_iterations), ..*self }
    }

    /// Charges this operation with the iterations a finished child used.
    pub fn absorb(&mut self, child: &Operation) {
        self.deadline.charge(child.deadline.used);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverError {
    Timeout {
        device: DeviceId,
        generation: Generation,
        kind: OperationKind,
        reg: RegisterId,
        expected: u64,
        /// The last status read; `None` when the deadline allowed no read at all.
        actual: Option<u64>,
        elapsed_ns: u64,
        /// The iteration budget, not the clock, ended the wait: the counter froze or crawled.
        frozen_clock: bool,
    },
    Bus { device: DeviceId, generation: Generation, kind: OperationKind, reg: RegisterId },
}

/// One bounded look at the hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step<T> {
    /// Nothing happened; `status` is what the register reads.
    Pending { status: u64 },
    /// An unrelated message or event was handled. The deadline still counts; no backoff.
    Traffic { status: u64 },
    Ready(T),
}

/// Polls until `step` is ready, within `op`'s deadline, backing off only after empty steps.
/// `op` is charged the iterations used. Each step must itself be bounded.
pub fn poll_until<T>(
    op: &mut Operation,
    now_ns: impl Fn() -> u64,
    reg: RegisterId,
    expected: u64,
    mut step: impl FnMut() -> Result<Step<T>, PollError>,
    mut backoff: impl FnMut(),
) -> Result<T, DriverError> {
    let entry_ns = now_ns();
    // The bounded poll's own first reading is this one, so its window ends at op's deadline.
    let first = Cell::new(Some(entry_ns));
    let (last, traffic, used) = (Cell::new(None), Cell::new(false), Cell::new(0u32));
    let result = poll_bounded(
        || first.take().unwrap_or_else(&now_ns),
        op.deadline.remaining_ns(entry_ns),
        op.deadline.iterations_left(),
        || {
            used.set(used.get() + 1);
            Ok(match step()? {
                Step::Ready(value) => Some(value),
                Step::Pending { status } => { last.set(Some(status)); traffic.set(false); None }
                Step::Traffic { status } => { last.set(Some(status)); traffic.set(true); None }
            })
        },
        || if !traffic.get() { backoff() },
    );
    op.deadline.charge(used.get());
    let (device, generation, kind) = (op.device, op.generation, op.kind);
    match result {
        Ok(value) => Ok(value),
        Err(PollError::BusFault) => Err(DriverError::Bus { device, generation, kind, reg }),
        Err(e) => Err(DriverError::Timeout {
            device, generation, kind, reg, expected, actual: last.get(),
            elapsed_ns: op.deadline.elapsed_ns(now_ns()),
            frozen_clock: e == PollError::BudgetExhausted,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: u64 = 1_000;
    const STATUS: RegisterId = RegisterId(0x1c);

    fn op(now_ns: u64, timeout_ns: u64, iterations: u32) -> Operation {
        Operation { device: DeviceId(3), generation: Generation(9), kind: OperationKind::Reset, deadline: Deadline::new(now_ns, timeout_ns, iterations) }
    }

    #[test]
    fn missing_response_times_out_with_the_register_story() {
        let clock = Cell::new(1_000 * US);
        let mut reset = op(clock.get(), 50 * US, 1_000_000);
        let mut backoffs = 0;
        let result = poll_until(&mut reset, || clock.get(), STATUS, 0x1, || {
            clock.set(clock.get() + US);
            Ok(Step::<()>::Pending { status: 0x80 })
        }, || backoffs += 1);
        assert_eq!(result, Err(DriverError::Timeout {
            device: DeviceId(3), generation: Generation(9), kind: OperationKind::Reset, reg: STATUS,
            expected: 0x1, actual: Some(0x80), elapsed_ns: 50 * US, frozen_clock: false,
        }));
        assert_eq!((backoffs, reset.deadline.iterations_left()), (50, 1_000_000 - 50));
        assert!(reset.deadline.expired(clock.get()));

        // A response in time returns its value; a bus fault keeps the operation's identity.
        let mut probe = op(0, 50 * US, 10);
        let mut reads = 0;
        assert_eq!(poll_until(&mut probe, || 0, STATUS, 1, || { reads += 1; Ok(if reads == 3 { Step::Ready(7) } else { Step::Pending { status: 0 } }) }, || ()), Ok(7));
        assert_eq!(probe.deadline.iterations_left(), 7);
        assert_eq!(poll_until::<()>(&mut probe, || 0, STATUS, 1, || Err(PollError::BusFault), || ()),
            Err(DriverError::Bus { device: DeviceId(3), generation: Generation(9), kind: OperationKind::Reset, reg: STATUS }));
    }

    #[test]
    fn continuous_traffic_cannot_outrun_the_deadline() {
        // A mailbox that always has another unrelated message: every iteration is busy.
        let clock = Cell::new(0);
        let mut boot = op(0, 100 * US, u32::MAX);
        let mut handled = 0u64;
        let result = poll_until(&mut boot, || clock.get(), RegisterId(20), 0xAC, || {
            handled += 1;
            clock.set(clock.get() + 3 * US);
            Ok(Step::<()>::Traffic { status: handled })
        }, || panic!("no backoff while traffic flows"));
        let Err(DriverError::Timeout { actual, elapsed_ns, frozen_clock: false, .. }) = result else { panic!("{result:?}") };
        assert_eq!((handled, actual, elapsed_ns), (34, Some(34), 102 * US));

        // The same flood on a frozen counter ends on the iteration budget.
        let mut boot = op(0, 100 * US, 500);
        let result = poll_until(&mut boot, || 0, RegisterId(20), 0xAC, || Ok(Step::<()>::Traffic { status: 1 }), || ());
        assert!(matches!(result, Err(DriverError::Timeout { frozen_clock: true, elapsed_ns: 0, .. })), "{result:?}");
        assert_eq!(boot.deadline.iterations_left(), 0);
    }

    #[test]
    fn nested_children_stay_inside_the_parent() {
        let clock = Cell::new(0);
        let mut parent = op(0, 100 * US, 1_000);
        clock.set(70 * US);
        // The child asks for a millisecond and 900 iterations; it gets what the parent has left.
        let mut child = parent.child(OperationKind::Mailbox, clock.get(), 1_000 * US, 900);
        assert_eq!((child.deadline.remaining_ns(clock.get()), child.deadline.iterations_left()), (30 * US, 900));
        assert_eq!((child.device, child.generation), (parent.device, parent.generation));
        let result = poll_until(&mut child, || clock.get(), STATUS, 1, || {
            clock.set(clock.get() + US);
            Ok(Step::<()>::Pending { status: 0 })
        }, || ());
        assert!(matches!(result, Err(DriverError::Timeout { kind: OperationKind::Mailbox, elapsed_ns, .. }) if elapsed_ns == 30 * US));
        parent.absorb(&child);
        assert!(parent.deadline.expired(clock.get()), "the child ended exactly at the parent's deadline");
        assert_eq!(parent.deadline.iterations_left(), 1_000 - 30);

        // A child of an expired parent never touches the hardware.
        let mut late = parent.child(OperationKind::Command, clock.get(), 50 * US, 10);
        let result = poll_until::<()>(&mut late, || clock.get(), STATUS, 1, || panic!("no read after the deadline"), || ());
        assert!(matches!(result, Err(DriverError::Timeout { actual: None, frozen_clock: false, .. })), "{result:?}");
        // Iterations nest the same way: a child cannot spend more than the parent has.
        let mut thrifty = op(0, u64::MAX, 5);
        assert_eq!(thrifty.child(OperationKind::Command, 0, 1, 100).deadline.iterations_left(), 5);
        thrifty.deadline.charge(9);
        assert_eq!(thrifty.child(OperationKind::Command, 0, 1, 100).deadline.iterations_left(), 0);
    }

    #[test]
    fn frozen_clock_escapes_on_the_iteration_budget() {
        let mut delay = op(42, 10 * US, 10_000);
        let mut spins = 0;
        let result = poll_until(&mut delay, || 42, STATUS, 1, || Ok(Step::<()>::Pending { status: 0 }), || spins += 1);
        assert_eq!(result, Err(DriverError::Timeout {
            device: DeviceId(3), generation: Generation(9), kind: OperationKind::Reset, reg: STATUS,
            expected: 1, actual: Some(0), elapsed_ns: 0, frozen_clock: true,
        }));
        assert_eq!(spins, 10_000);
        // A clock that jumps backwards reads as expired rather than restarting the window.
        let mut reset = op(1_000, 10 * US, 100);
        let result = poll_until::<()>(&mut reset, || 999, STATUS, 1, || panic!("expired"), || ());
        assert!(matches!(result, Err(DriverError::Timeout { frozen_clock: false, .. })));
    }
}
