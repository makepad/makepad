// SPDX-License-Identifier: MIT OR Apache-2.0
//! Guest event policy shared by SVM and VMX: which exceptions and instructions the host
//! intercepts, and the order in which what waits for a guest is delivered.
//!
//! #DB and #AC are intercepted because delivering either can raise it again (a stack or an
//! interrupt gate the guest set up so). The processor then loops inside the delivery and never
//! reaches an instruction boundary, where a host interrupt or a kick could stop it. With the
//! intercepts each turn of that loop is an exit.
#![forbid(unsafe_code)]

use makepad_os_core::hal::HalError;
use makepad_os_core::hv::{IrqInject, IRQ_KIND_EXCEPTION, IRQ_KIND_INTR, IRQ_KIND_NMI};

pub(crate) const VEC_DB: u8 = 1;
pub(crate) const VEC_AC: u8 = 17;
/// One bit per vector, as in the VMCS exception bitmap and the VMCB exception intercepts.
pub(crate) const EXCEPTION_INTERCEPTS: u32 = 1 << VEC_DB | 1 << VEC_AC;

// AMD APM Vol. 2: intercept vector 3 bit 22, and the exit codes that go with these intercepts.
pub(crate) const SVM_INTERCEPT_INVD: u32 = 1 << 22;
pub(crate) const SVM_EXIT_DB: u64 = 0x40 + VEC_DB as u64;
pub(crate) const SVM_EXIT_AC: u64 = 0x40 + VEC_AC as u64;
pub(crate) const SVM_EXIT_INVD: u64 = 0x76;

/// General-detect enable: delivering #DB clears it, injecting #DB does not.
const DR7_GD: u64 = 1 << 13;

pub(crate) fn dr7_on_debug(dr7: u64) -> u64 {
    dr7 & !DR7_GD
}

/// The guest's DR6 after the #DB that caused a VMX exit with this qualification: the exit leaves
/// the register alone. The breakpoint bits are replaced and the others accumulate.
pub(crate) fn dr6_on_debug(dr6: u64, qualification: u64) -> u64 {
    const BREAKPOINTS: u64 = 0xF;
    const BD_BS: u64 = 1 << 13 | 1 << 14;
    /// Bus lock and RTM: clear in DR6 when they happened.
    const ACTIVE_LOW: u64 = 1 << 11 | 1 << 16;
    (dr6 & !BREAKPOINTS | qualification & (BREAKPOINTS | BD_BS)) & !(qualification & ACTIVE_LOW)
}

/// The #DB or #AC in a VMX exit's interruption information, as the event to inject again, and
/// whether INT1 raised it: RIP is then still on that instruction and has to move past it.
pub(crate) fn intercepted_exception(info: u64, error_code: u32) -> Option<(IrqInject, bool)> {
    const PRIVILEGED_SOFTWARE: u8 = 5;
    let (vector, kind) = (info as u8, (info >> 8) as u8 & 7);
    let int1 = (vector, kind) == (VEC_DB, PRIVILEGED_SOFTWARE);
    if info & 1 << 31 == 0 || !(int1 || kind == IRQ_KIND_EXCEPTION && matches!(vector, VEC_DB | VEC_AC)) {
        return None;
    }
    Some((exception(vector, (info & 1 << 11 != 0).then_some(error_code)), int1))
}

pub(crate) fn exception(vector: u8, error_code: Option<u32>) -> IrqInject {
    IrqInject { vector, kind: IRQ_KIND_EXCEPTION, has_error_code: u8::from(error_code.is_some()), _pad: 0, error_code: error_code.unwrap_or(0) }
}

/// What waits to be delivered to one vCPU: a FIFO of 4 injected events, and ahead of it what the
/// guest already had coming. Those two have places of their own, so a full FIFO loses neither.
#[derive(Clone, Copy)]
pub(crate) struct IrqQueue {
    /// An exception to deliver, new or cut short. It belongs to the instruction at RIP.
    exception: Option<IrqInject>,
    /// An interrupt or NMI whose delivery an exit cut short.
    interrupted: Option<IrqInject>,
    buf: [IrqInject; 4],
    head: u8,
    len: u8,
}

impl IrqQueue {
    pub(crate) const fn new() -> Self {
        const NONE: IrqInject = IrqInject { vector: 0, kind: 0, has_error_code: 0, _pad: 0, error_code: 0 };
        Self { exception: None, interrupted: None, buf: [NONE; 4], head: 0, len: 0 }
    }

    pub(crate) fn len(&self) -> usize {
        self.len as usize + usize::from(self.exception.is_some()) + usize::from(self.interrupted.is_some())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn push(&mut self, irq: IrqInject) -> Result<(), HalError> {
        if self.len as usize >= self.buf.len() {
            return Err(HalError::NoSpace);
        }
        let idx = (self.head as usize + self.len as usize) % self.buf.len();
        self.buf[idx] = irq;
        self.len += 1;
        Ok(())
    }

    pub(crate) fn peek(&self) -> Option<IrqInject> {
        self.exception.or(self.interrupted).or_else(|| (self.len != 0).then(|| self.buf[self.head as usize]))
    }

    pub(crate) fn pop(&mut self) -> Option<IrqInject> {
        if let Some(event) = self.exception.take().or_else(|| self.interrupted.take()) {
            return Some(event);
        }
        if self.len == 0 {
            return None;
        }
        let irq = self.buf[self.head as usize];
        self.head = ((self.head as usize + 1) % self.buf.len()) as u8;
        self.len -= 1;
        Some(irq)
    }

    /// Takes back an event whose delivery an exit cut short (`exit_int_info`,
    /// `IDT_VECTORING_INFO`). Only one event is delivered at a time and it left the queue for
    /// that, so its place is free. One raised by an instruction (INT n, INT3, INTO, INT1) is
    /// not kept: RIP still names that instruction, which raises it again.
    pub(crate) fn requeue(&mut self, event: IrqInject) {
        match event.kind {
            IRQ_KIND_EXCEPTION if !matches!(event.vector, 3 | 4) => self.exception = Some(event),
            IRQ_KIND_INTR | IRQ_KIND_NMI => self.interrupted = Some(event),
            _ => {}
        }
    }

    /// An intercepted #DB or #AC, to deliver next. Both are benign: one that cut another
    /// exception's delivery short goes first, and that instruction raises the other again.
    pub(crate) fn raise(&mut self, event: IrqInject) {
        self.exception = Some(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(vector: u8, kind: u8) -> IrqInject {
        IrqInject { vector, kind, ..IrqInject::default() }
    }

    #[test]
    fn a_full_queue_keeps_the_interrupted_event_and_the_exception() {
        let mut q = IrqQueue::new();
        for v in 32..36 { q.push(event(v, IRQ_KIND_INTR)).unwrap(); }
        assert_eq!(q.push(event(36, IRQ_KIND_INTR)), Err(HalError::NoSpace));
        q.requeue(event(80, IRQ_KIND_INTR));
        q.raise(exception(VEC_AC, Some(0)));
        assert_eq!(q.len(), 6);
        let order: [u8; 6] = core::array::from_fn(|_| {
            let next = q.peek().unwrap();
            assert_eq!(q.pop(), Some(next));
            next.vector
        });
        assert_eq!(order, [VEC_AC, 80, 32, 33, 34, 35]);
        assert!(q.is_empty() && q.pop().is_none() && q.peek().is_none());
    }

    #[test]
    fn an_exception_cut_short_does_not_displace_the_interrupt_it_cut_short() {
        let mut q = IrqQueue::new();
        q.requeue(event(2, IRQ_KIND_NMI));
        q.raise(event(VEC_DB, IRQ_KIND_EXCEPTION));
        let db = q.pop().unwrap();
        q.requeue(db);
        assert_eq!([q.pop(), q.pop(), q.pop()], [Some(db), Some(event(2, IRQ_KIND_NMI)), None]);
        for soft in [event(0x80, 4), event(VEC_DB, 5), event(3, 6), event(3, IRQ_KIND_EXCEPTION)] {
            q.requeue(soft);
            assert!(q.is_empty());
        }
    }

    #[test]
    fn debug_and_alignment_exceptions_are_intercepted() {
        assert_eq!(EXCEPTION_INTERCEPTS, 0x2_0002);
        assert_eq!((SVM_EXIT_DB, SVM_EXIT_AC), (0x41, 0x51));
        assert_eq!(SVM_EXIT_INVD, 0x60 + u64::from(SVM_INTERCEPT_INVD.trailing_zeros()));
        assert_eq!(intercepted_exception(0x8000_0B11, 0), Some((exception(VEC_AC, Some(0)), false)));
        assert_eq!(intercepted_exception(0x8000_0301, 7), Some((exception(VEC_DB, None), false)));
        assert_eq!(intercepted_exception(0x8000_0501, 7), Some((exception(VEC_DB, None), true)));
        for other in [0x301, 0x8000_0202, 0x8000_030E] { assert_eq!(intercepted_exception(other, 0), None); }
    }

    #[test]
    fn debug_registers_follow_the_exit() {
        const INIT: u64 = 0xFFFF_0FF0;
        assert_eq!(dr6_on_debug(INIT, 1 << 14), INIT | 1 << 14);
        assert_eq!(dr6_on_debug(INIT | 1 << 14 | 0b11, 0b100), INIT | 1 << 14 | 0b100);
        assert_eq!(dr6_on_debug(INIT, 1 << 16), INIT & !(1 << 16));
        assert_eq!(dr7_on_debug(0x2400), 0x400);
    }
}
