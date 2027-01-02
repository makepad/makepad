//! Early console on a DesignWare 8250 APB UART (32-bit register stride, as the device tree's
//! `reg-shift = <2>` says), with a RAM ring of everything printed. The board names the UART.
//!
//! The loader leaves the UART at the console's rate, so no divisor is touched.

#[cfg(not(feature = "board-apple"))]
use super::{mmu, pstore_console};
#[cfg(not(feature = "board-apple"))]
use core::sync::atomic::AtomicU64;
#[cfg(not(feature = "board-apple"))]
use makepad_os_core::console_ring::try_tx_text;
use core::fmt::{self, Write};
use core::sync::atomic::{fence, AtomicBool, Ordering};
use makepad_os_core::{console_ring::LockFreeConsoleRing, lockdep};

#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub use super::board::rk3399::{fan_is_on, fan_on_early, GPIO4_PA, UART2_PA};
#[cfg(not(feature = "board-apple"))]
const THR: u64 = 0x00;
#[cfg(not(feature = "board-apple"))]
const LSR: u64 = 0x14;
#[cfg(not(feature = "board-apple"))]
const LSR_THRE: u32 = 1 << 5;
/// How long a byte may wait for the transmitter (about 10 ms at 115200 baud is 100 bytes).
#[cfg(not(feature = "board-apple"))]
const THRE_SPINS: u32 = 200_000;

#[cfg(not(feature = "board-apple"))]
static UART_VA: AtomicU64 = AtomicU64::new(0);
static CONSOLE_RING: LockFreeConsoleRing = LockFreeConsoleRing::new();
#[cfg(not(feature = "board-apple"))]
static UART_TX_RING: LockFreeConsoleRing = LockFreeConsoleRing::new();
static FATAL_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(not(feature = "board-apple"))]
static PENDING_LF: AtomicBool = AtomicBool::new(false);
#[cfg(not(feature = "board-apple"))]
const USR: u64 = 0x7c;
#[cfg(not(feature = "board-apple"))]
const USR_TFNF: u32 = 1 << 1;
#[cfg(not(feature = "board-apple"))]
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// The transmitter's interrupt: it says that the FIFO ran empty, and is on only while text waits.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
mod tx_irq {
    use super::*;
    use crate::drv::irq::MissedIrqs;

    const IER: u64 = 0x04;
    const IER_THRE: u32 = 1 << 1;
    /// What the FIFO holds: 6 ms at the console's rate.
    const FIFO_BYTES: usize = 64;
    /// Longer than any FIFO takes. Text that still waits then was not reported.
    const LATE_NS: u64 = 50_000_000;

    static LIVE: AtomicBool = AtomicBool::new(false);
    /// When it was last turned on; 0 once it came.
    static ARMED_NS: AtomicU64 = AtomicU64::new(0);
    static MISSED: MissedIrqs = MissedIrqs::new();

    fn set(on: bool) {
        let va = UART_VA.load(Ordering::Acquire);
        if va == 0 { return; }
        wr(va, IER, if on { IER_THRE } else { 0 });
        // Complete at the UART before the line is looked at again.
        let _ = rd(va, IER);
    }

    /// The line is attached (`true`), or its text goes out at the scheduler's ticks again.
    pub fn use_irq(on: bool) {
        LIVE.store(on, Ordering::Release);
        set(false);
        if on { arm(); }
    }

    /// After a drain by a thread or a dispatcher: the interrupt takes over what is left.
    pub(super) fn arm() {
        fence(Ordering::SeqCst);
        if UART_TX_RING.is_empty() || !LIVE.load(Ordering::Acquire) { return; }
        ARMED_NS.store(super::super::timer::monotonic_ns().max(1), Ordering::Release);
        set(true);
    }

    /// Whether the interrupt is still to be counted on for the text that waits.
    pub(super) fn carries() -> bool {
        if !LIVE.load(Ordering::Acquire) { return false; }
        let armed = ARMED_NS.load(Ordering::Acquire);
        armed != 0 && super::super::timer::monotonic_ns().saturating_sub(armed) < LATE_NS
    }

    /// Text that waited for an interrupt which never came is a miss; a few in a row and the
    /// line is not used again. Before the drain that moves that text.
    pub(super) fn audit() {
        let armed = ARMED_NS.load(Ordering::Acquire);
        if armed == 0 || carries() || UART_TX_RING.is_empty() || !LIVE.load(Ordering::Acquire) { return; }
        if ARMED_NS.compare_exchange(armed, 0, Ordering::AcqRel, Ordering::Relaxed).is_err() { return; }
        if MISSED.timed_out(rd(UART_VA.load(Ordering::Acquire), LSR) & LSR_THRE != 0) {
            use_irq(false);
            CONSOLE_RING.push_chunk(b"[irq] uart2: does not report an empty FIFO, polled from now on\n");
        }
    }

    /// The handler: refills the FIFO. True if the FIFO was empty.
    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "moves at most one FIFO of text"))]
    pub fn interrupt() -> bool {
        set(false);
        let raised = rd(UART_VA.load(Ordering::Acquire), LSR) & LSR_THRE != 0;
        ARMED_NS.store(0, Ordering::Release);
        MISSED.delivered();
        if FATAL_ACTIVE.load(Ordering::Acquire) { return raised; }
        // Nothing sent: the ring is empty, or its drain was interrupted and arms this again.
        if UART_TX_RING.try_drain(FIFO_BYTES, try_tx_uart_nonblocking) != 0 { arm(); }
        raised
    }
}
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub use tx_irq::{interrupt as tx_interrupt, use_irq as use_tx_irq};

#[cfg(not(feature = "board-apple"))]
fn rd(va: u64, off: u64) -> u32 {
    // SAFETY: `va` is the mapped register block.
    unsafe { ((va + off) as *const u32).read_volatile() }
}
#[cfg(not(feature = "board-apple"))]
fn wr(va: u64, off: u64, v: u32) {
    // SAFETY: as above.
    unsafe { ((va + off) as *mut u32).write_volatile(v) }
}

#[cfg(not(feature = "board-apple"))]
pub fn init(uart_pa: u64) {
    UART_VA.store(mmu::mmio_va(uart_pa), Ordering::Release);
}

#[cfg(not(feature = "board-apple"))]
fn putc_fatal(b: u8) {
    let va = UART_VA.load(Ordering::Acquire);
    if va == 0 {
        return;
    }
    let mut spins = 0;
    while rd(va, LSR) & LSR_THRE == 0 {
        spins += 1;
        if spins > THRE_SPINS {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        core::hint::spin_loop();
    }
    wr(va, THR, u32::from(b));
}

struct Raw;

impl Write for Raw {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        #[cfg(feature = "board-apple")]
        if super::apple_mmu::is_ready() {
            super::apple_boot::apple_hw::log(s.as_bytes());
        }
        #[cfg(not(feature = "board-apple"))]
        pstore_console::append_fatal_bytes(s.as_bytes());
        #[cfg(not(feature = "board-apple"))]
        puts_fatal(s);
        Ok(())
    }
}

#[cfg(not(feature = "board-apple"))]
fn puts_fatal(s: &str) {
    for &b in s.as_bytes() {
        if b == b'\n' {
            putc_fatal(b'\r');
        }
        putc_fatal(b);
    }
}

/// One more line of the failing core's report, for a board whose `finish_fatal` can fail.
#[cfg(feature = "board-rk3566")]
pub fn fatal_line(args: fmt::Arguments) {
    let _ = Raw.write_fmt(args);
    let _ = Raw.write_str("\n");
}

/// One line to the UART alone, before a reset. It takes no lock and reaches no log.
#[cfg(feature = "board-rk3566")]
pub fn raw_line(args: fmt::Arguments) {
    struct Wire;
    impl Write for Wire {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            puts_fatal(s);
            Ok(())
        }
    }
    let _ = writeln!(Wire, "{args}");
}

#[cfg(not(feature = "board-apple"))]
fn try_tx_uart_nonblocking(bytes: &[u8]) -> usize {
    let va = UART_VA.load(Ordering::Acquire);
    if va == 0 { return bytes.len(); }
    let mut room = 0;
    try_tx_text(bytes, &PENDING_LF, |byte| {
        if FATAL_ACTIVE.load(Ordering::Acquire) { return false; }
        if room == 0 {
            let usr = rd(va, USR);
            if usr & USR_TFNF != 0 { room = 1; }
            else if usr == 0 && rd(va, LSR) & LSR_THRE != 0 { room = 16; }
            else { return false; }
        }
        wr(va, THR, u32::from(byte));
        room -= 1;
        true
    })
}

/// Whether text waits for a drain that no interrupt will do. The scheduler has a core come back
/// for it. The RK3566 needs no such call: its boot core keeps the tick.
#[cfg(not(feature = "board-rk3566"))]
pub fn pending() -> bool {
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    if CONSOLE_RING.is_empty() && tx_irq::carries() { return false; }
    #[cfg(not(feature = "board-apple"))]
    if !UART_TX_RING.is_empty() { return !FATAL_ACTIVE.load(Ordering::Acquire); }
    !CONSOLE_RING.is_empty() && !FATAL_ACTIVE.load(Ordering::Acquire)
}

/// Drains `ring` with `drain`, and looks again after giving its guard back: a writer that found
/// the guard taken meanwhile has left its text to this core. Text that two passes could not move
/// (a full FIFO, a chunk still being written) is for the next caller, see `pending`.
fn drain_all(ring: &LockFreeConsoleRing, mut drain: impl FnMut() -> usize) {
    // Pairs with the same fence of the other side: this core sees the text, or that one the guard free.
    fence(Ordering::SeqCst);
    let mut stuck = 0;
    while stuck < 2 {
        stuck = if drain() == 0 { stuck + 1 } else { 0 };
        fence(Ordering::SeqCst);
        if ring.is_empty() { break; }
    }
}

pub fn try_drain(_max_uart_bytes: usize) {
    if FATAL_ACTIVE.load(Ordering::Acquire) || !lockdep::can_drain_console_now::<super::Arm64>() { return; }
    drain_all(&CONSOLE_RING, || CONSOLE_RING.try_drain(4096, |chunk| {
        if FATAL_ACTIVE.load(Ordering::Acquire) { return 0; }
        #[cfg(feature = "board-apple")]
        if super::apple_mmu::is_ready() { super::apple_boot::apple_hw::log(chunk); }
        #[cfg(not(feature = "board-apple"))]
        {
            pstore_console::append(chunk, false);
            UART_TX_RING.push_chunk(chunk);
        }
        chunk.len()
    }));
    #[cfg(not(feature = "board-apple"))]
    {
        #[cfg(feature = "board-rk3399")]
        tx_irq::audit();
        let mut left = _max_uart_bytes;
        drain_all(&UART_TX_RING, || {
            let sent = UART_TX_RING.try_drain(left, try_tx_uart_nonblocking);
            left -= sent;
            sent
        });
        #[cfg(feature = "board-rk3399")]
        tx_irq::arm();
    }
}

/// Waits until every line printed so far is in the retained logs, for `console_ring::SETTLE_NS` at
/// most. Another core may be moving some of them, or may be writing a log: this waits for no lock, and
/// what it cannot move stays in the console's ring. False if some text is not in the logs.
#[cfg(feature = "board-rk3566")]
#[must_use]
pub fn settle() -> bool {
    let may_drain = lockdep::can_drain_console_now::<super::Arm64>();
    let fatal = || FATAL_ACTIVE.load(Ordering::Acquire);
    let settled = CONSOLE_RING.settle(|chunk| {
        if !may_drain || fatal() || !pstore_console::try_append(chunk) { return false; }
        UART_TX_RING.push_chunk(chunk);
        true
    }, super::timer::monotonic_ns, fatal);
    // What the UART has room for. The next drain sends the rest.
    UART_TX_RING.try_drain(64, try_tx_uart_nonblocking);
    settled
}

pub fn print(args: fmt::Arguments) {
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    CONSOLE_RING.print(args);
    try_drain(64);
}

pub fn write_bytes(bytes: &[u8]) {
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    CONSOLE_RING.push_chunk(bytes);
    try_drain(64);
}

#[cfg(not(feature = "board-apple"))]
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed) + CONSOLE_RING.dropped_bytes() + UART_TX_RING.dropped_bytes()
}

/// The end of the line: interrupts off, the report written without the console lock (its
/// holder may be what failed), then this core stops. On Apple, once the
/// MMU is up, the board's terminal path takes over: crash slot, USB-C log, reset.
pub fn fatal(write: impl FnOnce(&mut dyn Write)) -> ! {
    // SAFETY: masking interrupts on this core.
    unsafe { core::arch::asm!("msr daifset, #0xf", options(nomem, nostack)) };
    #[cfg(feature = "board-apple")]
    {
        FATAL_ACTIVE.store(true, Ordering::Release);
        if super::apple_mmu::is_ready() {
            super::apple_boot::apple_wdt::fatal_exception(|| write(&mut Raw));
        }
    }
    #[cfg(not(feature = "board-apple"))]
    FATAL_ACTIVE.store(true, Ordering::Release);
    #[cfg(not(feature = "board-apple"))]
    if pstore_console::begin_fatal(super::core_index() as u32) {
        write(&mut Raw);
        pstore_console::finish_fatal();
    }
    loop {
        if super::psci::kexec_park_requested() {
            super::psci::park_if_requested();
        }
        // SAFETY: waiting for an event (including a kexec park SEV from core 0).
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}
