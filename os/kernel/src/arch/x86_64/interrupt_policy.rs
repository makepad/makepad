//! The vector map, who owns each message-signalled vector, and which core it goes to.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

pub const VEC_TIMER: u8 = 0x30;
/// IOAPIC pin `gsi` arrives on vector `VEC_IRQ_BASE + gsi` (see `PlatformIrqController::enable`).
pub const VEC_IRQ_BASE: u8 = 0x40;
pub const IRQ_LINES: usize = 24;
/// Fences a core's device interrupts (`idt::drain_core`). It ranks below every message-signalled
/// vector, so a core takes it only once it has handled all of those that were pending.
pub const VEC_DEVICE_FENCE: u8 = 0x5F;
/// Message-signalled interrupts (PCIe MSI-X / MSI) arrive on `VEC_MSIX_BASE..+MSIX_VECTORS`:
/// everything between the fence and the kernel's own IPIs. A vector means the same on every
/// core, so moving one to another core changes only the message's destination.
pub const VEC_MSIX_BASE: u8 = 0x60;
pub const MSIX_VECTORS: usize = (VEC_TLB_SHOOTDOWN - VEC_MSIX_BASE) as usize;
pub const VEC_TLB_SHOOTDOWN: u8 = 0xF0;
pub const VEC_WATCHDOG: u8 = 0xF1;
pub const VEC_RESCHEDULE: u8 = 0xF2;
pub const VEC_ICACHE_SYNC: u8 = 0xF3;
pub const VEC_HV_SYNC: u8 = 0xF4;
pub const VEC_HALT: u8 = 0xFE;
pub const VEC_SPURIOUS: u8 = 0xFF;

/// The vectors with one fixed meaning, besides the exceptions and the IOAPIC lines.
const FIXED: [u8; 9] = [
    VEC_TIMER, VEC_DEVICE_FENCE, VEC_TLB_SHOOTDOWN, VEC_WATCHDOG, VEC_RESCHEDULE, VEC_ICACHE_SYNC, VEC_HV_SYNC, VEC_HALT, VEC_SPURIOUS,
];

const _: () = {
    assert!(VEC_IRQ_BASE as usize + IRQ_LINES <= VEC_DEVICE_FENCE as usize && VEC_DEVICE_FENCE >> 4 < VEC_MSIX_BASE >> 4);
    let mut i = 0;
    while i < FIXED.len() {
        assert!(msix_slot(FIXED[i]).is_none());
        i += 1;
    }
};

/// The slot of a message-signalled vector.
pub const fn msix_slot(vector: u8) -> Option<usize> {
    if vector >= VEC_MSIX_BASE && ((vector - VEC_MSIX_BASE) as usize) < MSIX_VECTORS {
        Some((vector - VEC_MSIX_BASE) as usize)
    } else {
        None
    }
}

/// One core's device fence. Requests are numbered, so a late answer to one that timed out
/// neither answers another nor blocks it.
pub struct DeviceFence {
    requested: AtomicU32,
    seen: AtomicU32,
    passed: AtomicU32,
}

impl DeviceFence {
    pub const fn new() -> Self {
        Self { requested: AtomicU32::new(0), seen: AtomicU32::new(0), passed: AtomicU32::new(0) }
    }

    /// A new request. The caller sends the core its fence interrupt next.
    pub fn request(&self) -> u32 {
        self.requested.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    /// On the core, in the fence interrupt. True when the core must send itself another: a
    /// request seen here for the first time may be younger than this interrupt, with a device
    /// interrupt still pending behind it. The next fence comes after that one.
    #[must_use]
    pub fn take(&self) -> bool {
        let seen = self.seen.load(Ordering::Relaxed);
        self.passed.store(seen, Ordering::Release);
        let requested = self.requested.load(Ordering::Acquire);
        self.seen.store(requested, Ordering::Relaxed);
        requested != seen
    }

    pub fn has_passed(&self, request: u32) -> bool {
        self.passed.load(Ordering::Acquire).wrapping_sub(request) as i32 >= 0
    }
}

/// Who handles each message-signalled vector. A slot goes free -> busy (its context is being
/// set) -> its handler's address -> retired -> free. A retired slot calls nobody and is handed
/// to nobody: its owner frees it once no core can still have an interrupt of it pending, and
/// one whose drain failed stays retired for good.
pub struct Vectors<const N: usize> {
    slots: [VectorSlot; N],
}

struct VectorSlot {
    state: AtomicUsize,
    ctx: AtomicU32,
}

const FREE: usize = 0;
const BUSY: usize = 1;
const RETIRED: usize = 2;

impl<const N: usize> Vectors<N> {
    pub const fn new() -> Self {
        Self { slots: [const { VectorSlot { state: AtomicUsize::new(FREE), ctx: AtomicU32::new(0) } }; N] }
    }

    /// Claims a free slot for the handler at address `handler`, called with `ctx`.
    pub fn claim(&self, handler: usize, ctx: u32) -> Option<usize> {
        debug_assert!(handler > RETIRED);
        let i = self.slots.iter().position(|s| s.state.compare_exchange(FREE, BUSY, Ordering::AcqRel, Ordering::Acquire).is_ok())?;
        self.slots[i].ctx.store(ctx, Ordering::Release);
        self.slots[i].state.store(handler, Ordering::Release);
        Some(i)
    }

    /// The handler and context an interrupt on slot `i` goes to. The context is stable while a
    /// handler runs: the slot cannot be freed before the interrupt has ended.
    pub fn handler(&self, i: usize) -> Option<(usize, u32)> {
        let slot = &self.slots[i];
        match slot.state.load(Ordering::Acquire) {
            FREE | BUSY | RETIRED => None,
            handler => Some((handler, slot.ctx.load(Ordering::Acquire))),
        }
    }

    /// Takes slot `i` from its handler. `false` if it has none: of two callers one wins.
    pub fn retire(&self, i: usize) -> bool {
        let state = &self.slots[i].state;
        let cur = state.load(Ordering::Acquire);
        cur > RETIRED && state.compare_exchange(cur, RETIRED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// Frees a retired slot. Only its retirer calls this, after the drain.
    pub fn free(&self, i: usize) {
        self.slots[i].ctx.store(0, Ordering::Release);
        let freed = self.slots[i].state.compare_exchange(RETIRED, FREE, Ordering::AcqRel, Ordering::Acquire);
        debug_assert!(freed.is_ok());
    }

    /// Slots that are not free, the retired ones included.
    #[cfg(any(test, feature = "selftest"))]
    pub fn in_use(&self) -> usize {
        self.slots.iter().filter(|s| s.state.load(Ordering::Acquire) != FREE).count()
    }
}

/// Which core a device interrupt should go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Affinity {
    /// The boot core, which no Hard-RT thread ever takes.
    Boot,
    /// The worker core with the fewest device vectors; the boot core on a machine without one.
    Worker,
}

/// One core as the steering sees it.
#[derive(Clone, Copy, Debug)]
pub struct IrqCore {
    pub core: u32,
    /// Online, run by the OS (not claimed by a Hard-RT thread, not parked), and with an APIC id
    /// a message can name.
    pub eligible: bool,
    /// An SMT sibling of the boot core: it shares the execution units the others spare.
    pub beside_boot: bool,
}

/// Where each message-signalled vector is sent now, and every core it was sent to since it was
/// claimed: those are the cores to drain before it is used again.
pub struct Steering<const N: usize> {
    target: [Option<u8>; N],
    visited: [u64; N],
}

impl<const N: usize> Steering<N> {
    pub const fn new() -> Self {
        Self { target: [None; N], visited: [0; N] }
    }

    pub fn target(&self, i: usize) -> Option<u32> {
        self.target[i].map(u32::from)
    }

    fn load(&self, core: u32) -> usize {
        self.target.iter().filter(|t| t.map(u32::from) == Some(core)).count()
    }

    /// Cost: one pass over the vectors per eligible core, when a route is made or moved.
    pub fn pick(&self, affinity: Affinity, cores: impl Iterator<Item = IrqCore>) -> u32 {
        if affinity == Affinity::Boot {
            return 0;
        }
        cores.filter(|c| c.core != 0 && c.eligible).min_by_key(|c| (c.beside_boot, self.load(c.core), c.core)).map_or(0, |c| c.core)
    }

    /// Slot `i`'s message now names `core`.
    pub fn aim(&mut self, i: usize, core: u32) {
        self.target[i] = Some(core as u8);
        self.visited[i] |= 1 << core;
    }

    /// Slot `i`'s message is masked at its device: nothing moves it to a core any more.
    pub fn detach(&mut self, i: usize) {
        self.target[i] = None;
    }

    /// The cores (a bit each) that may still have an interrupt of the detached slot `i`.
    pub fn take_visited(&mut self, i: usize) -> u64 {
        debug_assert!(self.target[i].is_none());
        core::mem::take(&mut self.visited[i])
    }
}

// TSS slots are one-based in an interrupt gate. Zero would push onto the interrupted stack.

pub const DF: u8 = 1;
pub const NMI: u8 = 2;
pub const MC: u8 = 3;
pub const FAULT: u8 = 4;
pub const IRQ: u8 = 5;

pub const fn ist(vector: u8) -> u8 {
    match vector {
        8 => DF,
        2 => NMI,
        18 => MC,
        0..=31 => FAULT,
        _ => IRQ,
    }
}

/// MADT polarity and trigger are two-bit fields. Reserved encodings stay masked.
pub fn redirection(flags: u16, sci: bool) -> Option<u32> {
    let flag = |bits| match bits {
        0 => Some(sci),
        1 => Some(false),
        3 => Some(true),
        _ => None,
    };
    let low = flag(flags & 3)?;
    let level = flag((flags >> 2) & 3)?;
    Some((u32::from(low) << 13) | (u32::from(level) << 15))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idt_ist_disjoint_nmi_df_pf_test() {
        assert_eq!([ist(8), ist(2), ist(18), ist(14), ist(13)], [1, 2, 3, 4, 4]);
        for v in 0..=255 {
            if !matches!(v, 2 | 8 | 18) {
                assert_eq!(ist(v), if v < 32 { 4 } else { 5 });
            }
        }
    }

    #[test]
    fn madt_override_and_sci_defaults() {
        assert_eq!(redirection(0, false), Some(0));
        assert_eq!(redirection(0, true), Some(0xa000));
        assert_eq!(redirection(0xd, true), Some(0x8000));
        assert_eq!(redirection(7, false), Some(0x2000));
        assert_eq!(redirection(2, false), None);
        assert_eq!(redirection(8, true), None);
    }

    fn cores(n: u32) -> impl Iterator<Item = IrqCore> + Clone {
        (0..n).map(|core| IrqCore { core, eligible: true, beside_boot: false })
    }

    #[test]
    fn vectors_are_distinct_and_clear_of_reserved_ones() {
        static VECTORS: Vectors<MSIX_VECTORS> = Vectors::new();
        assert!(MSIX_VECTORS > 128);
        let mut seen = [false; 256];
        for n in 0..MSIX_VECTORS {
            let slot = VECTORS.claim(0x1000 + n, n as u32).unwrap();
            let vector = VEC_MSIX_BASE + slot as u8;
            assert_eq!(msix_slot(vector), Some(slot));
            assert!(!core::mem::replace(&mut seen[usize::from(vector)], true));
            assert!(vector >= 32 && !FIXED.contains(&vector));
            assert!(!(VEC_IRQ_BASE..VEC_IRQ_BASE + IRQ_LINES as u8).contains(&vector));
            assert_eq!(VECTORS.handler(slot), Some((0x1000 + n, n as u32)));
        }
        assert_eq!(VECTORS.claim(0x1000, 0), None);
        assert_eq!(VECTORS.in_use(), MSIX_VECTORS);
    }

    #[test]
    fn retired_vector_is_neither_delivered_nor_reused_before_its_drain() {
        let vectors = Vectors::<2>::new();
        let (a, b) = (vectors.claim(0x1000, 7).unwrap(), vectors.claim(0x2000, 8).unwrap());
        assert!(vectors.retire(a) && !vectors.retire(a));
        assert_eq!(vectors.handler(a), None);
        assert_eq!(vectors.claim(0x3000, 9), None);
        assert_eq!(vectors.in_use(), 2);
        vectors.free(a);
        assert_eq!(vectors.handler(a), None);
        assert_eq!(vectors.claim(0x3000, 9), Some(a));
        assert_eq!(vectors.handler(a), Some((0x3000, 9)));
        assert_eq!(vectors.handler(b), Some((0x2000, 8)));
    }

    #[test]
    fn a_device_fence_answers_only_requests_it_came_after() {
        let fence = DeviceFence::new();
        // A request that timed out, and a younger one made before the first interrupt is taken.
        let late = fence.request();
        let young = fence.request();
        assert!(fence.take());
        assert!(!fence.has_passed(late) && !fence.has_passed(young));
        // Made while the second interrupt is on its way: that one answers only the first two.
        let next = fence.request();
        assert!(fence.take());
        assert!(fence.has_passed(late) && fence.has_passed(young) && !fence.has_passed(next));
        assert!(!fence.take());
        assert!(fence.has_passed(next));
        // An interrupt nobody waits for sends no other.
        assert!(!fence.take());
    }

    #[test]
    fn every_core_a_vector_visited_is_drained_once() {
        let mut s = Steering::<2>::new();
        assert_eq!(s.take_visited(0), 0);
        s.aim(0, 3);
        s.aim(0, 63);
        s.aim(1, 3);
        assert_eq!(s.target(0), Some(63));
        s.detach(0);
        assert_eq!(s.target(0), None);
        assert_eq!(s.take_visited(0), 1 << 3 | 1 << 63);
        assert_eq!(s.take_visited(0), 0);
        assert_eq!(s.target(1), Some(3));
    }

    #[test]
    fn steering_spreads_over_eligible_workers() {
        let mut s = Steering::<64>::new();
        // Core 1 is the boot core's sibling, 2 is held by a Hard-RT thread, 5 is offline.
        let machine = || cores(7).map(|c| IrqCore { eligible: !matches!(c.core, 2 | 5), beside_boot: c.core == 1, ..c });
        for i in 0..63 {
            let core = s.pick(Affinity::Worker, machine());
            s.aim(i, core);
        }
        assert_eq!([0, 1, 2, 3, 4, 5, 6].map(|c| s.load(c)), [0, 0, 0, 21, 21, 0, 21]);
        assert_eq!(s.pick(Affinity::Boot, machine()), 0);
        // A core that lost its vectors is the next to get one.
        s.detach(1);
        assert_eq!(s.pick(Affinity::Worker, machine()), 4);
        // The sibling is still better than the boot core itself.
        assert_eq!(s.pick(Affinity::Worker, machine().take(3)), 1);
    }

    #[test]
    fn steering_falls_back_to_the_boot_core() {
        let s = Steering::<4>::new();
        assert_eq!(s.pick(Affinity::Worker, cores(1)), 0);
        assert_eq!(s.pick(Affinity::Worker, cores(4).map(|c| IrqCore { eligible: c.core == 0, ..c })), 0);
        assert_eq!(s.pick(Affinity::Worker, core::iter::empty()), 0);
    }
}
